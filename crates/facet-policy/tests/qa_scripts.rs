//! `verify.qa_scripts` names the programs that check a project as a whole. No file is one
//! unless the configuration says so.

use facet_policy::{FacetConfig, PolicyEngine};

fn policy(qa_scripts: &[&str]) -> PolicyEngine {
    let mut config = FacetConfig::default();
    config.verify.qa_scripts = qa_scripts.iter().map(|glob| (*glob).to_owned()).collect();
    PolicyEngine::new(config).expect("policy")
}

#[test]
fn no_file_is_a_qa_script_by_default() {
    let policy = policy(&[]);

    assert!(!policy.is_qa_script("scene/tooling/check-site-spatial.ts"));
    assert!(!policy.is_qa_script("qa/check_quality.py"));
    assert!(!policy.is_qa_script("scripts/verify-plan.ts"));
}

#[test]
fn a_file_the_configuration_names_is_a_qa_script() {
    let policy = policy(&["**/check-*.ts", "tools/verify_*.py"]);

    assert!(policy.is_qa_script("scene/tooling/check-site-spatial.ts"));
    assert!(policy.is_qa_script("check-root.ts"));
    assert!(policy.is_qa_script("tools/verify_scene.py"));
    assert!(policy.is_qa_script("scene\\tooling\\check-site-spatial.ts"));
    assert!(!policy.is_qa_script("src/checker.ts"));
    assert!(!policy.is_qa_script("other/verify_scene.py"));
}

#[test]
fn a_test_file_is_never_a_qa_script() {
    let policy = policy(&["**/check-*.ts"]);

    assert!(!policy.is_qa_script("test/check-totals.test.ts"));
    assert!(!policy.is_qa_script("test/check-totals.spec.ts"));
}

#[test]
fn the_setting_is_read_from_the_verify_table_and_left_out_when_empty() {
    let named: FacetConfig =
        toml::from_str("[verify]\nqa_scripts = [\"**/check-*.ts\"]\n").expect("config");
    let unnamed = toml::to_string(&FacetConfig::default()).expect("serialize");

    assert_eq!(named.verify.qa_scripts, ["**/check-*.ts"]);
    assert!(!unnamed.contains("qa_scripts"), "{unnamed}");
}
