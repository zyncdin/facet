use facet_core::{AnchorScheme, AnchorUri, FacetError, StructuralHash};
use jsonc_parser::cst::{CstNode, CstObject, CstRootNode};
use jsonc_parser::ParseOptions;
use serde_json::{Map, Value};

use crate::schema_idl::{extract_openapi_refs, normalize_openapi_path};
use crate::{ApiCallRef, ParsedFile, ParsedSymbol, SymbolKind};

/// Parses a JSON / JSONC file (e.g., `messages/en.json`, `package.json`) into key-level anchors.
/// For `i18n` catalogues, nested JSON objects are recursively flattened into dotted keys
/// (e.g. `billing.errors.tax_id.not_found`) while keeping flat dotted keys working identically.
pub fn parse_jsonc_file(
    rel_path: &str,
    scheme: AnchorScheme,
    source: &str,
) -> Result<ParsedFile, FacetError> {
    let root = CstRootNode::parse(source, &ParseOptions::default()).map_err(|e| {
        FacetError::ParseError {
            file: rel_path.to_owned(),
            reason: e.to_string(),
        }
    })?;

    let mut symbols = Vec::new();
    let mut api_calls = Vec::new();
    if let Some(obj) = root.object_value() {
        if scheme == AnchorScheme::I18n {
            let mut cursor = 0usize;
            collect_i18n_object(rel_path, source, &obj, "", &mut cursor, &mut symbols)?;
        } else if is_openapi_json_object(&obj) {
            collect_openapi_json_object(rel_path, source, &obj, &mut symbols, &mut api_calls)?;
        } else {
            let mut cursor = 0usize;
            for prop in obj.properties() {
                let key = match prop.name() {
                    Some(n) => match n.decoded_value() {
                        Ok(v) => v,
                        Err(_) => continue,
                    },
                    None => continue,
                };
                let slice = prop.to_string();
                let start = source[cursor..]
                    .find(&slice)
                    .map(|p| cursor + p)
                    .or_else(|| source.find(&slice))
                    .unwrap_or(0);
                let end = (start + slice.len()).min(source.len());
                cursor = end;

                // Decompose 3D scene / CAD collection arrays (`works`, `buildings`, `homes`,
                // `objects`, `meshes`, `materials`, `zones`, `layers`, `features`, `items`) into
                // named `SceneEntity` anchors so agents can slice individual scene elements out of
                // 30k-line scene JSON files!
                let mut scene_entity_count = 0usize;
                if is_scene_collection_key(&key) {
                    if let Some(arr) = prop.value().and_then(|v| v.as_array()) {
                        scene_entity_count = collect_scene_array_entities(
                            rel_path,
                            scheme,
                            source,
                            &key,
                            &arr,
                            start,
                            &mut symbols,
                        )?;
                    }
                }

                let signature_stub = if scene_entity_count > 0 {
                    format!(
                        "\"{key}\": [ /* {scene_entity_count} named scene entities; slice scene:{key}/<name> */ ]"
                    )
                } else if slice.len() > 400 {
                    format!("\"{key}\": /* {} bytes */", slice.len())
                } else {
                    slice.clone()
                };
                let anchor = AnchorUri::new(scheme, rel_path, format!("ptr:/{key}"))?;
                symbols.push(ParsedSymbol {
                    anchor,
                    name: key,
                    kind: SymbolKind::JsonSection,
                    exported: true,
                    byte_span: start..end,
                    signature_stub,
                    hash: StructuralHash::from_str_content(&slice),
                    contract_hash: StructuralHash::from_str_content(&slice),
                    references: Vec::new(),
                    member_calls: Vec::new(),
                    enum_members: Vec::new(),
                });
            }
        }
    }

    Ok(ParsedFile {
        rel_path: rel_path.to_owned(),
        scheme,
        content_hash: StructuralHash::from_str_content(source),
        symbols,
        imports: Vec::new(),
        routes: Vec::new(),
        table_refs: Vec::new(),
        i18n_refs: Vec::new(),
        event_refs: Vec::new(),
        job_refs: Vec::new(),
        api_calls,
    })
}

fn is_scene_collection_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "works"
            | "buildings"
            | "homes"
            | "objects"
            | "meshes"
            | "materials"
            | "zones"
            | "layers"
            | "features"
            | "items"
            | "cabanas"
            | "pools"
            | "towers"
            | "nodes"
    )
}

fn collect_scene_array_entities(
    rel_path: &str,
    scheme: AnchorScheme,
    source: &str,
    array_key: &str,
    arr: &jsonc_parser::cst::CstArray,
    prop_start: usize,
    symbols: &mut Vec<ParsedSymbol>,
) -> Result<usize, FacetError> {
    // Group elements by label (`what` / `name` / `id` / `code` / `label` / `title`) so repeated
    // instances like 12 identical `"a pergola's slatted louvre"` stay compact while unique items
    // get exact spliceable spans!
    struct EntityGroup {
        label: String,
        first_span: std::ops::Range<usize>,
        count: usize,
    }
    let mut groups: std::collections::BTreeMap<String, EntityGroup> =
        std::collections::BTreeMap::new();
    let mut elem_cursor = prop_start;

    for elem in arr.elements() {
        let Some(obj) = elem.as_object() else {
            continue;
        };
        let label = obj.properties().into_iter().find_map(|p| {
            let pname = p.name()?.decoded_value().ok()?;
            if matches!(
                pname.as_str(),
                "what" | "name" | "id" | "code" | "label" | "title"
            ) {
                p.value()?
                    .as_string_lit()?
                    .decoded_value()
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            } else {
                None
            }
        });
        let Some(label) = label else {
            continue;
        };
        let slug = slugify_scene_label(&label);
        if slug.is_empty() {
            continue;
        }
        let raw_elem = elem.to_string();
        let start = source[elem_cursor..]
            .find(&raw_elem)
            .map(|p| elem_cursor + p)
            .or_else(|| source[prop_start..].find(&raw_elem).map(|p| prop_start + p))
            .unwrap_or(prop_start);
        let end = (start + raw_elem.len()).min(source.len());
        elem_cursor = end;

        if let Some(existing) = groups.get_mut(&slug) {
            existing.count += 1;
        } else if groups.len() < 160 {
            groups.insert(
                slug,
                EntityGroup {
                    label,
                    first_span: start..end,
                    count: 1,
                },
            );
        }
    }

    let emitted = groups.len();
    for (slug, grp) in groups {
        let body = &source[grp.first_span.clone()];
        let selector = format!("scene:{array_key}/{slug}");
        let anchor = AnchorUri::new(scheme, rel_path, &selector)?;
        let stub = if grp.count > 1 {
            format!(
                "// scene entity `{}` ({} instances in `{array_key}`; showing first, {} bytes)",
                grp.label,
                grp.count,
                body.len()
            )
        } else {
            format!("// scene entity `{}` ({} bytes)", grp.label, body.len())
        };
        symbols.push(ParsedSymbol {
            anchor,
            name: grp.label,
            kind: SymbolKind::SceneEntity,
            exported: true,
            byte_span: grp.first_span,
            signature_stub: stub.clone(),
            hash: StructuralHash::from_str_content(body),
            contract_hash: StructuralHash::from_str_content(&stub),
            references: Vec::new(),
            member_calls: Vec::new(),
            enum_members: Vec::new(),
        });
    }

    Ok(emitted)
}

fn slugify_scene_label(label: &str) -> String {
    let mut words = Vec::new();
    let mut cur = String::new();
    for c in label.chars() {
        if c.is_ascii_alphanumeric() {
            cur.push(c.to_ascii_lowercase());
        } else if !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
            if words.len() >= 8 {
                break;
            }
        }
    }
    if !cur.is_empty() && words.len() < 8 {
        words.push(cur);
    }
    words.join("_")
}

fn is_openapi_json_object(obj: &CstObject) -> bool {
    obj.properties().into_iter().any(|p| {
        p.name()
            .and_then(|n| n.decoded_value().ok())
            .is_some_and(|k| matches!(k.as_str(), "openapi" | "swagger"))
    })
}

fn collect_openapi_json_object(
    rel_path: &str,
    source: &str,
    obj: &CstObject,
    symbols: &mut Vec<ParsedSymbol>,
    api_calls: &mut Vec<ApiCallRef>,
) -> Result<(), FacetError> {
    let mut cursor = 0usize;
    for prop in obj.properties() {
        let Some(key) = prop.name().and_then(|n| n.decoded_value().ok()) else {
            continue;
        };
        if key == "paths" {
            if let Some(paths_obj) = prop.value().and_then(|v| v.as_object()) {
                for path_prop in paths_obj.properties() {
                    let Some(raw_path) = path_prop.name().and_then(|n| n.decoded_value().ok())
                    else {
                        continue;
                    };
                    let norm_path = normalize_openapi_path(&raw_path);
                    if let Some(methods_obj) = path_prop.value().and_then(|v| v.as_object()) {
                        for m_prop in methods_obj.properties() {
                            let Some(m_key) = m_prop.name().and_then(|n| n.decoded_value().ok())
                            else {
                                continue;
                            };
                            let m_upper = m_key.to_ascii_uppercase();
                            if !matches!(
                                m_upper.as_str(),
                                "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD" | "OPTIONS"
                            ) {
                                continue;
                            }
                            let slice = m_prop.to_string();
                            let start = source[cursor..]
                                .find(&slice)
                                .map(|p| cursor + p)
                                .or_else(|| source.find(&slice))
                                .unwrap_or(0);
                            let end = (start + slice.len()).min(source.len());
                            cursor = end;
                            let route_sig = format!("{m_upper} {norm_path}");
                            let anchor = AnchorUri::new(
                                AnchorScheme::Json,
                                rel_path,
                                format!("openapi:{route_sig}"),
                            )?;
                            let mut refs = extract_openapi_refs(&slice);
                            if let Some(op_obj) = m_prop.value().and_then(|v| v.as_object()) {
                                for sub in op_obj.properties() {
                                    if sub.name().and_then(|n| n.decoded_value().ok()).as_deref()
                                        == Some("operationId")
                                    {
                                        if let Some(op_id) = sub
                                            .value()
                                            .and_then(|v| v.as_string_lit())
                                            .and_then(|s| s.decoded_value().ok())
                                        {
                                            refs.push(op_id);
                                        }
                                    }
                                }
                            }
                            let stub = format!("{route_sig} (OpenAPI JSON operation)");
                            api_calls.push(ApiCallRef {
                                from_anchor: anchor.clone(),
                                method: m_upper,
                                path: norm_path.clone(),
                            });
                            symbols.push(ParsedSymbol {
                                anchor,
                                name: route_sig,
                                kind: SymbolKind::ContractOperation,
                                exported: true,
                                byte_span: start..end,
                                signature_stub: stub.clone(),
                                hash: StructuralHash::from_str_content(&slice),
                                contract_hash: StructuralHash::from_str_content(&stub),
                                references: refs,
                                member_calls: Vec::new(),
                                enum_members: Vec::new(),
                            });
                        }
                    }
                }
            }
        } else if key == "components" || key == "definitions" {
            let schemas_obj = if key == "definitions" {
                prop.value().and_then(|v| v.as_object())
            } else {
                prop.value().and_then(|v| v.as_object()).and_then(|comp| {
                    comp.properties().into_iter().find_map(|p| {
                        (p.name().and_then(|n| n.decoded_value().ok()).as_deref()
                            == Some("schemas"))
                        .then(|| p.value().and_then(|v| v.as_object()))
                        .flatten()
                    })
                })
            };
            if let Some(schemas) = schemas_obj {
                for s_prop in schemas.properties() {
                    let Some(name) = s_prop.name().and_then(|n| n.decoded_value().ok()) else {
                        continue;
                    };
                    let slice = s_prop.to_string();
                    let start = source[cursor..]
                        .find(&slice)
                        .map(|p| cursor + p)
                        .or_else(|| source.find(&slice))
                        .unwrap_or(0);
                    let end = (start + slice.len()).min(source.len());
                    cursor = end;
                    let mut props = Vec::new();
                    if let Some(s_obj) = s_prop.value().and_then(|v| v.as_object()) {
                        for p in s_obj.properties() {
                            if p.name().and_then(|n| n.decoded_value().ok()).as_deref()
                                == Some("properties")
                            {
                                if let Some(p_obj) = p.value().and_then(|v| v.as_object()) {
                                    for field in p_obj.properties() {
                                        if let Some(fk) =
                                            field.name().and_then(|n| n.decoded_value().ok())
                                        {
                                            props.push(fk);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    let refs = extract_openapi_refs(&slice);
                    let anchor =
                        AnchorUri::new(AnchorScheme::Json, rel_path, format!("schema:{name}"))?;
                    let stub = format!("schema {name} ({} properties)", props.len());
                    symbols.push(ParsedSymbol {
                        anchor,
                        name,
                        kind: SymbolKind::SchemaModel,
                        exported: true,
                        byte_span: start..end,
                        signature_stub: stub.clone(),
                        hash: StructuralHash::from_str_content(&slice),
                        contract_hash: StructuralHash::from_str_content(&format!(
                            "{stub}:{}",
                            props.join(",")
                        )),
                        references: refs,
                        member_calls: Vec::new(),
                        enum_members: props,
                    });
                }
            }
        }
    }
    Ok(())
}

fn collect_i18n_object(
    rel_path: &str,
    source: &str,
    obj: &CstObject,
    prefix: &str,
    cursor: &mut usize,
    symbols: &mut Vec<ParsedSymbol>,
) -> Result<(), FacetError> {
    for prop in obj.properties() {
        let key = match prop.name() {
            Some(n) => match n.decoded_value() {
                Ok(v) => v,
                Err(_) => continue,
            },
            None => continue,
        };
        let full_key = if prefix.is_empty() {
            key
        } else {
            format!("{prefix}.{key}")
        };
        if let Some(CstNode::Container(container)) = prop.value() {
            if let Some(child_obj) = container.as_object() {
                collect_i18n_object(rel_path, source, &child_obj, &full_key, cursor, symbols)?;
                continue;
            }
        }
        let slice = prop.to_string();
        let start = source[*cursor..]
            .find(&slice)
            .map(|rel| *cursor + rel)
            .or_else(|| source.find(&slice))
            .unwrap_or(0);
        let end = (start + slice.len()).min(source.len());
        if end > *cursor {
            *cursor = end;
        }
        let anchor = AnchorUri::new(AnchorScheme::I18n, rel_path, format!("key:{full_key}"))?;
        let stub = format!(
            "\"{full_key}\": {}",
            prop.value().map_or_else(String::new, |v| v.to_string())
        );
        symbols.push(ParsedSymbol {
            anchor,
            name: full_key,
            kind: SymbolKind::I18nKey,
            exported: true,
            byte_span: start..end,
            signature_stub: stub,
            hash: StructuralHash::from_str_content(&slice),
            contract_hash: StructuralHash::from_str_content(&slice),
            references: Vec::new(),
            member_calls: Vec::new(),
            enum_members: Vec::new(),
        });
    }
    Ok(())
}

/// Validates JSON / JSONC syntax cleanly.
pub fn validate_jsonc_syntax(rel_path: &str, source: &str) -> Result<(), FacetError> {
    CstRootNode::parse(source, &ParseOptions::default()).map_err(|e| FacetError::ParseError {
        file: rel_path.to_owned(),
        reason: e.to_string(),
    })?;
    Ok(())
}

/// Projects only the requested keys (flat or nested dotted paths) from a physical JSON/JSONC file
/// into a clean flat virtual JSON object (`{ "billing.errors.tax_id.not_found": "..." }`).
pub fn project_json_keys(source: &str, keys: &[String]) -> Result<String, FacetError> {
    let val = jsonc_parser::parse_to_serde_value(source, &ParseOptions::default())
        .map_err(|e| FacetError::ParseError {
            file: "json".to_owned(),
            reason: e.to_string(),
        })?
        .unwrap_or(Value::Object(Map::new()));

    let mut subset = Map::new();
    if let Value::Object(map) = val {
        for k in keys {
            if let Some(v) = map.get(k) {
                subset.insert(k.clone(), v.clone());
            } else if let Some(v) = get_nested_value(&map, k) {
                subset.insert(k.clone(), v.clone());
            }
        }
    }
    serde_json::to_string_pretty(&Value::Object(subset))
        .map_err(|e| FacetError::Internal(e.to_string()))
}

fn get_nested_value<'a>(root: &'a Map<String, Value>, dotted_key: &str) -> Option<&'a Value> {
    let mut parts = dotted_key.split('.').peekable();
    let mut current_map = root;
    while let Some(part) = parts.next() {
        let val = current_map.get(part)?;
        if parts.peek().is_none() {
            return Some(val);
        }
        current_map = val.as_object()?;
    }
    None
}

/// Losslessly splices an edited subset JSON object back into the full physical JSON/JSONC file
/// via `jsonc-parser`'s CST, preserving all comments, formatting, and untouched sibling keys.
/// Transparently handles both flat dotted keys and nested object trees.
pub fn putback_json_keys(
    physical_source: &str,
    projected_keys: &[String],
    edited_subset_json: &str,
) -> Result<String, FacetError> {
    let root = CstRootNode::parse(physical_source, &ParseOptions::default()).map_err(|e| {
        FacetError::ParseError {
            file: "json".to_owned(),
            reason: e.to_string(),
        }
    })?;

    let edited_val: Value =
        jsonc_parser::parse_to_serde_value(edited_subset_json, &ParseOptions::default())
            .map_err(|e| FacetError::ParseError {
                file: "json_slice".to_owned(),
                reason: e.to_string(),
            })?
            .unwrap_or(Value::Object(Map::new()));

    let Value::Object(edited_map) = edited_val else {
        return Err(FacetError::AnchorCorrupted {
            anchor: "json_slice".to_owned(),
            reason: "edited JSON slice must be an object".to_owned(),
        });
    };

    let root_obj = root.object_value_or_set();
    let uses_nested_layout = projected_keys
        .iter()
        .any(|k| root_obj.get(k).is_none() && resolve_nested_prop(&root_obj, k).is_some());

    // Remove keys that were projected in the slice and explicitly deleted by the agent.
    for old_key in projected_keys {
        if !edited_map.contains_key(old_key) {
            if let Some(prop) = root_obj.get(old_key) {
                prop.remove();
            } else if let Some(prop) = resolve_nested_prop(&root_obj, old_key) {
                prop.remove();
            }
        }
    }

    // Update modified keys in place or append newly added keys (untouched keys remain verbatim!).
    for (k, v) in edited_map {
        let cst_val = serde_to_jsonc_input(&v);
        if let Some(prop) = root_obj.get(&k) {
            update_prop_if_changed(&prop, &v, cst_val);
        } else if let Some(prop) = resolve_nested_prop(&root_obj, &k) {
            update_prop_if_changed(&prop, &v, cst_val);
        } else if uses_nested_layout && k.contains('.') {
            insert_nested_prop(&root_obj, &k, cst_val);
        } else {
            root_obj.append(&k, cst_val);
        }
    }

    Ok(root.to_string())
}

fn update_prop_if_changed(
    prop: &jsonc_parser::cst::CstObjectProp,
    v: &Value,
    cst_val: jsonc_parser::cst::CstInputValue,
) {
    // Check if value actually changed so untouched keys preserve exact trivia (PutGet!).
    let existing = prop
        .value()
        .and_then(|node| serde_json::from_str::<Value>(&node.to_string()).ok());
    if existing.as_ref() != Some(v) {
        prop.set_value(cst_val);
    }
}

fn resolve_nested_prop(
    root_obj: &CstObject,
    dotted_key: &str,
) -> Option<jsonc_parser::cst::CstObjectProp> {
    let parts: Vec<&str> = dotted_key.split('.').collect();
    if parts.len() < 2 {
        return None;
    }
    let mut cur = root_obj.clone();
    for seg in &parts[..parts.len() - 1] {
        let prop = cur.get(seg)?;
        let val = prop.value()?;
        let CstNode::Container(container) = val else {
            return None;
        };
        cur = container.as_object()?;
    }
    cur.get(parts[parts.len() - 1])
}

fn insert_nested_prop(
    root_obj: &CstObject,
    dotted_key: &str,
    cst_val: jsonc_parser::cst::CstInputValue,
) {
    let parts: Vec<&str> = dotted_key.split('.').collect();
    if parts.len() < 2 {
        root_obj.append(dotted_key, cst_val);
        return;
    }
    let mut cur = root_obj.clone();
    for seg in &parts[..parts.len() - 1] {
        if let Some(existing) = cur.get(seg) {
            if let Some(CstNode::Container(container)) = existing.value() {
                if let Some(next_obj) = container.as_object() {
                    cur = next_obj;
                    continue;
                }
            }
        }
        cur.append(seg, jsonc_parser::cst::CstInputValue::Object(Vec::new()));
        if let Some(created) = cur.get(seg) {
            if let Some(CstNode::Container(container)) = created.value() {
                if let Some(next_obj) = container.as_object() {
                    cur = next_obj;
                    continue;
                }
            }
        }
        return;
    }
    cur.append(parts[parts.len() - 1], cst_val);
}

fn serde_to_jsonc_input(v: &Value) -> jsonc_parser::cst::CstInputValue {
    match v {
        Value::Null => jsonc_parser::cst::CstInputValue::Null,
        Value::Bool(b) => jsonc_parser::cst::CstInputValue::Bool(*b),
        Value::Number(n) => jsonc_parser::cst::CstInputValue::Number(n.to_string()),
        Value::String(s) => jsonc_parser::cst::CstInputValue::String(s.clone()),
        Value::Array(arr) => {
            jsonc_parser::cst::CstInputValue::Array(arr.iter().map(serde_to_jsonc_input).collect())
        }
        Value::Object(obj) => jsonc_parser::cst::CstInputValue::Object(
            obj.iter()
                .map(|(k, val)| (k.clone(), serde_to_jsonc_input(val)))
                .collect(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_jsonc_file, project_json_keys, putback_json_keys};
    use facet_core::AnchorScheme;

    #[test]
    fn jsonc_putback_preserves_comments_and_untouched_siblings() {
        let physical = "{\n  // Auth strings (do not touch)\n  \"auth.login\": \"Sign in\",\n  \"invoice.created\": \"Invoice #{id} created\",\n  \"invoice.invalid_amount\": \"Amount must be > 0\"\n}\n";
        let keys = vec![
            "invoice.created".to_owned(),
            "invoice.invalid_amount".to_owned(),
        ];

        // PutGet: unchanged round-trip must be byte-for-byte identical!
        let projected = project_json_keys(physical, &keys).expect("project");
        let same = putback_json_keys(physical, &keys, &projected).expect("putback");
        assert_eq!(same, physical);

        // Edit 1 key + add 1 new key -> comment & auth.login preserved byte-for-byte!
        let edited = r#"{
  "invoice.created": "Invoice #{id} created",
  "invoice.invalid_amount": "Amount must be positive",
  "invoice.invalid_currency": "Unsupported currency"
}"#;
        let updated = putback_json_keys(physical, &keys, edited).expect("putback edit");
        assert!(updated.contains("// Auth strings (do not touch)"));
        assert!(updated.contains("\"auth.login\": \"Sign in\""));
        assert!(updated.contains("\"invoice.invalid_amount\": \"Amount must be positive\""));
        assert!(updated.contains("\"invoice.invalid_currency\": \"Unsupported currency\""));
    }

    #[test]
    fn nested_i18n_json_extracts_and_roundtrips_losslessly() {
        let physical = "{\n  \"billing\": {\n    \"errors\": {\n      \"tax_id\": {\n        \"exists\": \"Already exists.\",\n        \"not_found\": \"Tax ID not found.\"\n      }\n    }\n  }\n}\n";
        let parsed = parse_jsonc_file(
            "modules/billing/messages/en.json",
            AnchorScheme::I18n,
            physical,
        )
        .expect("parse");
        assert!(parsed
            .symbols
            .iter()
            .any(|s| s.name == "billing.errors.tax_id.not_found"));

        let keys = vec!["billing.errors.tax_id.not_found".to_owned()];
        let projected = project_json_keys(physical, &keys).expect("project");
        assert!(projected.contains("Tax ID not found."));

        // PutGet identity!
        let same = putback_json_keys(physical, &keys, &projected).expect("putback same");
        assert_eq!(same, physical);

        // Mutate nested leaf + preserve sibling `"exists"`!
        let edited = r#"{
  "billing.errors.tax_id.not_found": "Tax registration ID not found.",
  "billing.errors.tax_id.expired": "Tax registration ID expired."
}"#;
        let updated = putback_json_keys(physical, &keys, edited).expect("putback edit");
        assert!(updated.contains("\"exists\": \"Already exists.\""));
        assert!(updated.contains("\"not_found\": \"Tax registration ID not found.\""));
        assert!(updated.contains("\"expired\": \"Tax registration ID expired.\""));
    }

    #[test]
    fn extracts_named_3d_scene_entities_from_large_json_arrays() {
        let src = r#"{
  "source": "Satellite trace",
  "works": [
    { "what": "the beach club's terrace", "fromM": 0.05, "toM": 0.56 },
    { "what": "the beach club's lagoon pool", "fromM": 0.56, "toM": 0.70 },
    { "what": "a pergola's slatted louvre", "fromM": 3.1, "toM": 3.25 },
    { "what": "a pergola's slatted louvre", "fromM": 3.1, "toM": 3.25 }
  ]
}"#;
        let parsed = parse_jsonc_file("scene/data/channel.json", AnchorScheme::Json, src)
            .expect("scene json parse");
        assert!(parsed
            .symbols
            .iter()
            .any(|s| s.kind == crate::SymbolKind::SceneEntity
                && s.anchor.selector() == "scene:works/the_beach_club_s_terrace"));
        assert!(parsed
            .symbols
            .iter()
            .any(|s| s.kind == crate::SymbolKind::SceneEntity
                && s.anchor.selector() == "scene:works/the_beach_club_s_lagoon_pool"));
        let louvre = parsed
            .symbols
            .iter()
            .find(|s| s.anchor.selector() == "scene:works/a_pergola_s_slatted_louvre")
            .expect("grouped louvre entity");
        assert!(louvre.signature_stub.contains("2 instances"));
    }
}
