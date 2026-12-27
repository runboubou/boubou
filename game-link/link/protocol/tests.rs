//! Checks the tool parameter rule against the JSON Schema 2020-12 meta-schema.

use super::*;

#[test]
fn ambiguous_turn_authority_is_rejected() {
    let line = r#"{"v":2,"s":2,"e":"k3h9x0qa","t":"event","id":"bell","gen":0,"kind":"bell","facts":{},"offered":[],"offered":["read"]}"#;
    assert_eq!(
        Message::parse(line).unwrap_err().rule,
        "each field may appear only once"
    );
}

/// One keyword and value per row, with the verdict of jsonschema 4.26.0's
/// `Draft202012Validator(META_SCHEMA).is_valid` without a format checker, which matches the
/// rule: formats and regular expressions are left to the runner.
#[test]
fn schema_matches_the_meta_schema() {
    let rows: Vec<Value> =
        serde_json::from_str(include_str!("meta_schema.json")).expect("the rows are JSON");
    let mut wrong = Vec::new();
    for row in &rows {
        let keyword = row["keyword"].as_str().expect("a keyword");
        let value = row["value"].clone();
        let valid = row["valid"].as_bool().expect("a verdict");
        let top = Value::Object(Map::from_iter([(keyword.to_owned(), value.clone())]));
        let nested = serde_json::json!({"properties": {"x": top.clone()}});
        for (place, candidate) in [("top", top), ("nested", nested)] {
            if schema(&candidate) != valid {
                wrong.push(format!(
                    "{place} {keyword}: {value} should be valid: {valid}"
                ));
            }
        }
    }
    assert_eq!(rows.len(), 371);
    assert!(
        wrong.is_empty(),
        "{} of {}:\n{}",
        wrong.len(),
        2 * rows.len(),
        wrong.join("\n")
    );
}
