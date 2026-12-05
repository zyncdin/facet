//! A slice of files with Windows line endings reads like any other. The carriage returns are
//! the file's: they are kept when an edit is written back and are no part of what is shown.

use facet_core::SliceMode;
use facet_graph::{plan_slice, PolyglotGraph, SliceRequest};
use facet_lens::project_slice;
use facet_policy::{FacetConfig, PolicyEngine};
use std::collections::BTreeMap;

const PRICING: &str = concat!(
    "/// What something costs.\n",
    "pub struct Price {\n",
    "    pub cents: u32,\n",
    "}\n",
    "\n",
    "impl Price {\n",
    "    /// Twice the price.\n",
    "    pub fn doubled(\n",
    "        &self,\n",
    "    ) -> Price {\n",
    "        Price {\n",
    "            cents: self.cents * 2,\n",
    "        }\n",
    "    }\n",
    "}\n",
);
const CART: &str = concat!(
    "use crate::pricing::Price;\n",
    "\n",
    "pub fn total(price: &Price) -> Price {\n",
    "    price.doubled()\n",
    "}\n",
);
const MIGRATION: &str = concat!(
    "CREATE TABLE public.invoices (\n",
    "  id uuid PRIMARY KEY,\n",
    "  amount_cents integer NOT NULL\n",
    ");\n",
);
const INVOICES: &str = concat!(
    "export async function listInvoices(db: Db) {\n",
    "  return db.query('SELECT id, amount_cents FROM public.invoices')\n",
    "}\n",
    "\n",
    "export function invoiceTitle(t: (key: string) => string) {\n",
    "  return t('billing.invoices.title')\n",
    "}\n",
);
const MESSAGES: &str = concat!(
    "{\n",
    "  \"billing\": {\n",
    "    \"invoices\": {\n",
    "      \"title\": \"Invoices\"\n",
    "    }\n",
    "  }\n",
    "}\n",
);

/// The slice of `target` in a repository whose every file has Windows line endings.
fn slice_of(target: &str, depth: usize) -> String {
    let files: BTreeMap<String, String> = [
        ("src/pricing.rs", PRICING),
        ("src/cart.rs", CART),
        ("db/migrations/0001_init.sql", MIGRATION),
        ("src/invoices.ts", INVOICES),
        ("messages/en.json", MESSAGES),
    ]
    .into_iter()
    .map(|(path, text)| (path.to_owned(), text.replace('\n', "\r\n")))
    .collect();
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let request = SliceRequest {
        target: target.to_owned(),
        depth,
        token_budget: 4000,
        ..SliceRequest::default()
    };
    let plan = plan_slice(&graph, &policy, &request);
    project_slice(&graph, &plan, "tx_preview", 1, SliceMode::Interactive)
        .document
        .render()
}

/// The lines of `slice` that end in a carriage return.
fn carriage_returns(slice: &str) -> Vec<&str> {
    slice
        .split('\n')
        .filter(|line| line.contains('\r'))
        .collect()
}

#[test]
fn bodies_and_signatures_are_shown_without_carriage_returns() {
    // What `total` reaches is shown whole when it is within the depth asked for, and by its
    // signature alone when it is past it.
    for depth in [2, 0] {
        let slice = slice_of("total", depth);

        assert!(slice.contains("Price.doubled"), "{slice}");
        assert_eq!(carriage_returns(&slice), Vec::<&str>::new(), "{slice}");
        // Either way it starts at the margin, as every anchor does.
        assert!(
            slice.contains("\n/// Twice the price.\npub fn doubled(\n    &self,\n"),
            "{slice}"
        );
    }
}

#[test]
fn tables_and_message_keys_are_shown_without_carriage_returns() {
    for target in ["listInvoices", "invoiceTitle"] {
        let slice = slice_of(target, 2);

        assert!(
            slice.contains("amount_cents") || slice.contains("Invoices"),
            "{slice}"
        );
        assert_eq!(carriage_returns(&slice), Vec::<&str>::new(), "{slice}");
    }
}
