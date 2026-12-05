//! A reference is linked by its name only when something says the name means that symbol.
//! A name a file imports from a package outside the repository, or a method called on
//! something the file has no way to hold, is no reference to code that happens to be called
//! the same.

use facet_graph::{plan_slice, PolyglotGraph, SliceRequest};
use facet_policy::{FacetConfig, PolicyEngine};
use std::collections::BTreeMap;

fn graph_of(files: &[(&str, &str)]) -> PolyglotGraph {
    let files: BTreeMap<String, String> = files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
        .collect();
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    PolyglotGraph::build_from_files(files, &policy).expect("graph")
}

/// The anchors with an edge to the symbol at `path` selected by `selector`.
fn linked_to(graph: &PolyglotGraph, path: &str, selector: &str) -> Vec<String> {
    let mut from: Vec<String> = graph
        .forward
        .iter()
        .filter(|(_, edges)| {
            edges
                .iter()
                .any(|edge| edge.to.path() == path && edge.to.selector() == selector)
        })
        .map(|(from, _)| from.to_string())
        .collect();
    from.sort();
    from
}

const ROBOTS: (&str, &str) = (
    "modules/seo/server/robots.ts",
    concat!(
        "export function createSeoRobotsService() {\n",
        "  return {\n",
        "    async render(site: string) {\n",
        "      return `Sitemap: ${site}/sitemap.xml`\n",
        "    },\n",
        "  }\n",
        "}\n",
    ),
);
const WAIT: (&str, &str) = (
    "packages/jobs/src/wait.ts",
    concat!(
        "export function waitFor(job: string) {\n",
        "  return job.length\n",
        "}\n",
    ),
);
const GATE: (&str, &str) = (
    "packages/ui/src/gate.tsx",
    concat!(
        "export function Gate(props: { allowed: boolean }) {\n",
        "  return props.allowed ? 'open' : 'shut'\n",
        "}\n",
    ),
);

#[test]
fn a_name_imported_from_a_package_outside_the_repository_is_no_reference_to_code_in_it() {
    let graph = graph_of(&[
        ROBOTS,
        WAIT,
        GATE,
        (
            "packages/ui/test/gate.test.tsx",
            concat!(
                "import { render, waitFor } from '@testing-library/react'\n",
                "import { expect, test } from 'bun:test'\n",
                "import { Gate } from '../src/gate'\n",
                "\n",
                "test('gate', async () => {\n",
                "  const view = render(Gate({ allowed: true }))\n",
                "  await waitFor(() => expect(view).toBeDefined())\n",
                "})\n",
            ),
        ),
        // A name that is imported is a binding of its own, wherever it is imported from: never
        // the method of some object.
        (
            "packages/ui/test/helpers.ts",
            "export { render } from '@testing-library/react'\n",
        ),
        (
            "packages/ui/test/local.test.tsx",
            concat!(
                "import { test } from 'bun:test'\n",
                "import { render } from './helpers'\n",
                "\n",
                "test('local', () => {\n",
                "  render('gate')\n",
                "})\n",
            ),
        ),
    ]);

    // The one method called `render` in the repository, and the one function called `waitFor`.
    let none: Vec<String> = Vec::new();
    assert_eq!(
        linked_to(&graph, ROBOTS.0, "createSeoRobotsService.render"),
        none
    );
    assert_eq!(linked_to(&graph, WAIT.0, "waitFor"), none);
    // What the test imports from the repository is still its subject.
    assert_eq!(linked_to(&graph, GATE.0, "Gate").len(), 1);
}

#[test]
fn a_method_of_something_imported_from_outside_the_repository_is_no_method_of_the_repository() {
    let plugin = (
        "packages/cli/src/bundle.ts",
        concat!(
            "export function createStripPlugin() {\n",
            "  return {\n",
            "    name: 'strip',\n",
            "    setup(build: { onLoad(): void }) {\n",
            "      build.onLoad()\n",
            "    },\n",
            "  }\n",
            "}\n",
        ),
    );
    let graph = graph_of(&[
        plugin,
        GATE,
        (
            "packages/cli/test/press.test.ts",
            concat!(
                "import userEvent from '@testing-library/user-event'\n",
                "import { test } from 'bun:test'\n",
                "\n",
                "test('press', async () => {\n",
                "  const user = userEvent.setup()\n",
                "  await user.keyboard('a')\n",
                "})\n",
            ),
        ),
    ]);

    // Same package, same name: but `userEvent` is not of this repository.
    let none: Vec<String> = Vec::new();
    assert_eq!(linked_to(&graph, plugin.0, "createStripPlugin.setup"), none);
}

const IGNORE_BODY: (&str, &str) = (
    "modules/identity/surfaces/api.ts",
    concat!(
        "export const IGNORE_BODY = {\n",
        "  safeParse: () => ({ success: true, data: undefined }),\n",
        "}\n",
    ),
);

#[test]
fn the_only_method_of_its_name_is_linked_where_an_import_leads_to_it() {
    let graph = graph_of(&[
        IGNORE_BODY,
        (
            "modules/billing/server/invoices.ts",
            concat!(
                "import { z } from 'zod'\n",
                "\n",
                "const invoiceSchema = z.object({ id: z.string() })\n",
                "\n",
                "export function parseInvoice(input: unknown) {\n",
                "  return invoiceSchema.safeParse(input)\n",
                "}\n",
            ),
        ),
        (
            "modules/billing/server/raw.ts",
            concat!(
                "export function parseRaw(schema: { safeParse(input: unknown): unknown }) {\n",
                "  return schema.safeParse(null)\n",
                "}\n",
            ),
        ),
        (
            "modules/billing/server/outside.ts",
            concat!(
                "import { IGNORE_BODY } from 'body-parsers'\n",
                "\n",
                "export function parseOutside(parser = IGNORE_BODY) {\n",
                "  return parser.safeParse(null)\n",
                "}\n",
            ),
        ),
        (
            "modules/billing/server/client.ts",
            concat!(
                "import { IGNORE_BODY } from '../../identity/surfaces/api'\n",
                "\n",
                "export function ping(parser = IGNORE_BODY) {\n",
                "  return parser.safeParse(null)\n",
                "}\n",
            ),
        ),
        (
            "modules/billing/server/probe.ts",
            concat!(
                "import * as api from '../../identity/surfaces/api'\n",
                "\n",
                "export function probe(body: typeof api.IGNORE_BODY) {\n",
                "  return body.safeParse(null)\n",
                "}\n",
            ),
        ),
    ]);

    // `invoiceSchema` comes from a library, `schema` is handed in, and the `IGNORE_BODY` of
    // `outside.ts` is another package's: nothing in those files leads to this one.
    assert_eq!(
        linked_to(&graph, IGNORE_BODY.0, "IGNORE_BODY.safeParse"),
        [
            "ts:modules/billing/server/client.ts#ping",
            "ts:modules/billing/server/probe.ts#probe",
        ]
    );
}

#[test]
fn a_name_imported_from_a_package_of_the_repository_is_looked_for_in_that_package() {
    let roles = |package: &str| {
        format!("export function canEdit(role: string) {{\n  return role === '{package}'\n}}\n")
    };
    let access = roles("access");
    let billing = roles("billing");
    let graph = graph_of(&[
        // The directory of a package need not be called what the package is.
        (
            "modules/access/contracts/package.json",
            "{ \"name\": \"@acme/access-contracts\" }\n",
        ),
        ("modules/access/contracts/src/roles.ts", access.as_str()),
        (
            "modules/billing/contracts/package.json",
            "{ \"name\": \"@acme/billing-contracts\" }\n",
        ),
        ("modules/billing/contracts/src/roles.ts", billing.as_str()),
        (
            "modules/billing/contracts/src/money.ts",
            "export function money(cents: number) {\n  return cents / 100\n}\n",
        ),
        (
            "apps/admin/src/page.ts",
            concat!(
                "import { canEdit, money } from '@acme/access-contracts'\n",
                "\n",
                "export function page(role: string) {\n",
                "  return canEdit(role) ? money(100) : 0\n",
                "}\n",
            ),
        ),
    ]);

    assert_eq!(
        linked_to(&graph, "modules/access/contracts/src/roles.ts", "canEdit"),
        ["ts:apps/admin/src/page.ts#page"]
    );
    let none: Vec<String> = Vec::new();
    assert_eq!(
        linked_to(&graph, "modules/billing/contracts/src/roles.ts", "canEdit"),
        none
    );
    // A package of the repository may hand on what another one defines: the only `money`
    // there is, is the one meant.
    assert_eq!(
        linked_to(&graph, "modules/billing/contracts/src/money.ts", "money"),
        ["ts:apps/admin/src/page.ts#page"]
    );
}

#[test]
fn what_a_file_takes_from_outside_the_repository_is_not_reported_as_unresolved() {
    let render = "export function render(page: string) {\n  return page.trim()\n}\n";
    let graph = graph_of(&[
        IGNORE_BODY,
        ("packages/cli/src/render.ts", render),
        ("packages/docs/src/render.ts", render),
        (
            "modules/billing/server/invoices.ts",
            concat!(
                "import { render } from '@react-email/render'\n",
                "import { z } from 'zod'\n",
                "\n",
                "const invoiceSchema = z.object({ id: z.string() })\n",
                "\n",
                "export function parseInvoice(input: unknown) {\n",
                "  const parsed = invoiceSchema.safeParse(input)\n",
                "  return render(String(parsed))\n",
                "}\n",
            ),
        ),
    ]);
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let request = SliceRequest {
        target: "parseInvoice".to_owned(),
        depth: 1,
        ..SliceRequest::default()
    };

    let plan = plan_slice(&graph, &policy, &request);

    // Two functions of the repository are called `render` and one method `safeParse`; this
    // file means none of them, and the linker has not failed to follow anything.
    let unresolved: Vec<(&str, &str)> = plan
        .unresolved_refs
        .iter()
        .map(|unresolved| (unresolved.target.as_str(), unresolved.reason.as_str()))
        .collect();
    assert_eq!(unresolved, Vec::<(&str, &str)>::new());
}

#[test]
fn a_rust_method_of_another_crate_is_linked_from_a_file_that_uses_the_crate() {
    let graph = graph_of(&[
        (
            "crates/ledger/src/lib.rs",
            concat!(
                "pub struct Ledger;\n",
                "\n",
                "impl Ledger {\n",
                "    pub fn settle(&self) -> u32 {\n",
                "        1\n",
                "    }\n",
                "}\n",
            ),
        ),
        (
            "crates/billing/src/lib.rs",
            concat!(
                "use ledger::Ledger;\n",
                "\n",
                "pub fn close(l: &Ledger) -> u32 {\n",
                "    l.settle()\n",
                "}\n",
            ),
        ),
        (
            "crates/chess/src/lib.rs",
            concat!(
                "use board::Position;\n",
                "\n",
                "pub fn finish(position: &Position) -> u32 {\n",
                "    position.settle()\n",
                "}\n",
            ),
        ),
    ]);

    // `position` is of a crate that is not in the repository.
    assert_eq!(
        linked_to(&graph, "crates/ledger/src/lib.rs", "Ledger.settle"),
        ["rs:crates/billing/src/lib.rs#close"]
    );
}
