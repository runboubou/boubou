use super::*;

#[test]
fn unquoted_identifiers_use_the_declared_string_or_numeric_branch() {
    for (schema, expected) in [
        (json!({}), json!(123)),
        (json!({"description":"A value"}), json!(123)),
        (json!({"type":["string","null"]}), json!("123")),
        (
            json!({"anyOf":[{"type":"string"},{"type":"boolean"}]}),
            json!("123"),
        ),
        (json!({"type":["integer","string"]}), json!("123")),
        (json!({"$ref":"#/$defs/id"}), json!("123")),
        (
            json!({"anyOf":[{"type":"string","enum":["current"]},{"type":"integer"}]}),
            json!(123),
        ),
        (
            json!({"oneOf":[{"type":"string","pattern":"^[a-z]+$"},{"type":"number"}]}),
            json!(123),
        ),
    ] {
        let tool = json!({"name":"lookup", "parameters":{"$defs":{"id":{"type":"string"}},
             "properties":{"id":schema}}});
        let call = resolve_call(
            &[tool],
            &json!("required"),
            ("lookup".into(), json!({"id":"123"})),
        )
        .unwrap();
        assert_eq!(
            call["function"]["arguments"],
            json!({"id":expected}).to_string()
        );
    }
}

fn lookup(rule: Value, args: Value) -> Option<Value> {
    let tools = [json!({"type":"function","name":"lookup","parameters":rule})];
    let batch = Decoded::Calls(vec![("lookup".into(), args)]);
    let Finish::Calls(calls) = batch.resolve(&tools, &json!("auto")) else {
        return None;
    };
    arguments(&calls[0]["function"]["arguments"])
}

#[test]
fn other_parameters_can_select_the_id_type_without_an_order_dependent_guess() {
    let branch = |local: bool, id: Value| json!({"properties":{"local":{"const":local},"id":id}});
    let account = branch(true, json!({"type":"string"}));
    let record = branch(false, json!({"type":"integer"}));
    for rule in [
        json!({"oneOf":[account,record]}),
        json!({"anyOf":[record,account]}),
        json!({"properties":{"id":{"type":["integer","string"]},"local":{"type":"boolean"}},
            "if":{"properties":{"local":{"const":true}}},"then":account,"else":record}),
    ] {
        for (flag, expected) in [
            ("true", json!({"local":true,"id":"123"})),
            ("True", json!({"local":true,"id":"123"})),
            ("false", json!({"local":false,"id":123})),
        ] {
            assert_eq!(
                lookup(rule.clone(), json!({"local":flag,"id":"123"})),
                Some(expected)
            );
        }
    }
    let raw = json!({"local":"true","id":"123"});
    let literal = json!({"properties":{"local":{"type":"string"}},
        "if":{"properties":{"local":{"const":"true"}}},
        "then":{"properties":{"id":{"type":"string"}}},"else":record});
    assert_eq!(lookup(literal, raw.clone()), Some(raw.clone()));
    for (constraint, expected) in [
        (json!({"minimum":100}), Some(json!(123))),
        (json!({"minimum":200}), None),
        (json!({"type":["integer","string"]}), Some(json!("123"))),
    ] {
        for rule in [
            json!({"if":{"properties":{"local":{"const":true}}},
                "then":{"properties":{"id":constraint}},"else":{"properties":{"id":{"type":"string"}}}}),
            json!({"oneOf":[branch(false,json!({"type":"string"})),branch(true,constraint.clone())]}),
        ] {
            assert_eq!(
                lookup(rule, raw.clone()),
                expected.as_ref().map(|id| json!({"local":true,"id":id}))
            );
        }
    }
    let left = json!({"properties":{"a":{"type":"string"},"b":{"type":"integer"}}});
    let right = json!({"properties":{"b":{"type":"string"},"a":{"type":"integer"}}});
    for rule in [
        json!({"oneOf":[left,right]}),
        json!({"anyOf":[left,right,{"additionalProperties":{"type":"integer"}}]}),
    ] {
        assert!(lookup(rule, json!({"a":"123","b":"456"})).is_none());
    }
    let lower_bound = json!({"properties":{"id":{"anyOf":[{"minimum":200},{"minimum":300}]}}});
    assert!(lookup(lower_bound, json!({"id":"123"})).is_none());
}

#[test]
fn changing_a_selector_cannot_evade_a_conditional_requirement() {
    let code = json!({"properties":{"code":{"const":"123"}}});
    for branch in [
        json!({"required":["target"]}),
        json!({"properties":{"code":{"type":"integer"}}}),
    ] {
        assert!(lookup(json!({"if":code,"then":branch}), json!({"code":"123"})).is_none());
    }
    let rule = json!({"if":{"properties":{"local":{"const":true}}},
        "then":{"properties":{"id":{"type":"integer"}}},"else":{"properties":{"id":{"type":"string"}}}});
    for (value, expected) in [
        ("True", json!({"local":true,"id":123})),
        ("false", json!({"local":false,"id":"123"})),
    ] {
        assert_eq!(
            lookup(rule.clone(), json!({"local":value,"id":"123"})),
            Some(expected)
        );
    }
}

#[test]
fn a_union_checks_the_whole_branch_including_patterns_and_bounds() {
    let numbers =
        json!({"properties":{"id":{"type":"integer","maximum":500},"count":{"type":"integer"}}});
    for id in [
        json!({"type":"string","pattern":"^[a-z]+$"}),
        json!({"type":"integer","minimum":1000}),
    ] {
        let rule = json!({"oneOf":[{"properties":{"id":id,"count":{"type":"string"}}},numbers]});
        assert_eq!(
            lookup(rule.clone(), json!({"id":"123","count":"5"})),
            Some(json!({"id":123,"count":5}))
        );
        assert!(lookup(rule, json!({"id":"789","count":"5"})).is_none());
    }
}

#[test]
fn tool_parameter_types_follow_the_complete_schema() {
    let params = json!({"type":"object","properties":{
        "i/d~":{"type":"string"},"flag":{"type":"boolean"},"payload":{},"value":{"minimum":2}
    }});
    for schema in [
        params.clone(),
        json!({"allOf":[params]}),
        json!({"$ref":"#/$defs/args","$defs":{"args":params}}),
    ] {
        let tool = json!({"name":"lookup","parameters":schema});
        let get = |args| {
            resolve_call(
                std::slice::from_ref(&tool),
                &json!("auto"),
                ("lookup".into(), args),
            )
            .and_then(|c| arguments(&c["function"]["arguments"]))
        };
        for (flag, expected) in [("True", true), ("False", false)] {
            let args = get(json!({"flag":flag,"i/d~":"123","payload":"[1,2]"})).unwrap();
            assert_eq!(args, json!({"flag":expected,"i/d~":"123","payload":[1,2]}));
        }
        assert_eq!(get(json!({"i/d~":"True"})), Some(json!({"i/d~":"True"})));
        assert!(get(json!({"flag":"maybe"})).is_none());
        assert!(get(json!({"value":"1"})).is_none());
        assert!(get(json!({"payload":r#"{"a":1,"a":2}"#})).is_none());
    }
}

#[test]
fn counting_refuses_a_prompt_that_cannot_be_sent_for_generation() -> Result<()> {
    let binding = crate::models::catalog::generation("Qwen3.5-4B-Q4_K_M", None).unwrap();
    let mut prompt = Prompt {
        messages: vec![],
        tools: vec![serde_json::json!({"type":"function","name":"unused","description":""})],
        tool_choice: Value::from("none"),
        context_tokens: binding.defaults.total,
        max_tokens: 64,
        temperature: 0.,
        top_p: 1.,
    };
    let padding = MAX_PROMPT - serde_json::to_vec(&(true, &prompt))?.len();
    prompt.tools[0]["description"] = "a".repeat(padding).into();
    let runtime = Runtime::new(&std::env::temp_dir().join("unused-boubou-cache"), true);
    assert_eq!(
        runtime
            .executor
            .count(&binding, &prompt, &|| panic!("started a worker"))?,
        None
    );
    Ok(())
}

fn chat(messages: Vec<Value>) -> Prompt {
    Prompt {
        messages,
        tools: vec![],
        tool_choice: "auto".into(),
        context_tokens: 8192,
        max_tokens: 128,
        temperature: 0.,
        top_p: 1.,
    }
}

fn text(role: &str) -> Value {
    json!({"role":role,"content":"text"})
}

fn calls(ids: &[&str]) -> Value {
    let calls: Vec<_> = ids
        .iter()
        .map(|id| json!({"id":id,"function":{"name":"read","arguments":"{}"}}))
        .collect();
    json!({"role":"assistant","tool_calls":calls})
}

fn output(id: &str) -> Value {
    json!({"role":"tool","tool_call_id":id,"content":"value"})
}

#[test]
fn complete_exchanges_accept_any_output_order_and_reused_ids() -> Result<()> {
    for messages in [
        vec![],
        vec![calls(&["a"]), output("a")],
        vec![
            text("system"),
            text("system"),
            text("user"),
            calls(&["a", "b"]),
            output("b"),
            output("a"),
            calls(&["b", "a"]),
            output("b"),
            output("a"),
            text("assistant"),
            text("user"),
        ],
    ] {
        validate_messages(&messages)?;
    }
    Ok(())
}

#[test]
fn malformed_histories_never_reach_a_worker() {
    let model = crate::models::catalog::generation("Qwen3.5-4B-Q4_K_M", None).unwrap();
    let runtime = Runtime::new(&std::env::temp_dir().join("unused-boubou-cache"), true);
    let check = || panic!("admitted malformed input");
    let with_arguments = |arguments: &str| {
        let mut call = calls(&["a"]);
        call["tool_calls"][0]["function"]["arguments"] = arguments.into();
        vec![call, output("a")]
    };
    for (messages, reason) in [
        (vec![text("caller")], "Invalid role"),
        (vec![text("user"), text("system")], "Misplaced instructions"),
        (
            vec![calls(&["a"]), text("system"), output("a")],
            "Misplaced instructions",
        ),
        (vec![output("a")], "Unmatched function output"),
        (
            vec![output("a"), calls(&["a"])],
            "Unmatched function output",
        ),
        (
            vec![calls(&["a"]), output("a"), output("a")],
            "Unmatched function output",
        ),
        (
            vec![calls(&["a", "b"]), output("a"), output("a")],
            "Unmatched function output",
        ),
        (
            vec![calls(&["a"]), output("a"), text("user"), output("a")],
            "Unmatched function output",
        ),
        (vec![calls(&["a"])], "Missing function output"),
        (
            vec![calls(&["a", "b"]), output("b")],
            "Missing function output",
        ),
        (
            vec![calls(&["a"]), calls(&["b"]), output("a"), output("b")],
            "Missing function output",
        ),
        (
            vec![calls(&["a", "b"]), output("a"), text("user"), output("b")],
            "Missing function output",
        ),
        (
            vec![calls(&["a", "a"]), output("a"), output("a")],
            "Invalid call ID",
        ),
        (vec![calls(&[""]), output("")], "Invalid call ID"),
        (with_arguments("{"), "Invalid function arguments"),
        (
            with_arguments(r#"{"id":1,"id":2}"#),
            "Invalid function arguments",
        ),
    ] {
        let prompt = chat(messages);
        let generation = runtime
            .generate(&model, &prompt, |_| panic!(), &check)
            .unwrap_err();
        assert_eq!(generation.to_string(), reason, "{:?}", prompt.messages);
    }
}

#[test]
fn text_only_models_refuse_functions_before_a_worker() {
    let pin = crate::test_support::gguf().record().unwrap().pin;
    let Ok(Model::Generation(model)) = Model::resolve_pin("generation", &pin, None) else {
        panic!("expected a text model")
    };
    let runtime = Runtime::new(&std::env::temp_dir().join("unused-boubou-cache"), true);
    let refused = |prompt: &Prompt| {
        runtime
            .generate(&model, prompt, |_| panic!(), &|| panic!("started a worker"))
            .unwrap_err()
            .to_string()
    };
    let mut prompt = chat(vec![text("user")]);
    prompt.tools = vec![json!({"type":"function","name":"read"})];
    for choice in ["auto", "none", "required"] {
        prompt.tool_choice = choice.into();
        assert_eq!(refused(&prompt), "Invalid tools");
    }
    prompt.tools.clear();
    assert_eq!(refused(&prompt), "Invalid tool_choice");
    assert_eq!(
        refused(&chat(vec![calls(&["a"]), output("a")])),
        "This model does not support function calls"
    );
    for choice in ["auto", "none"] {
        assert_eq!(validate_tools(&model, &[], &choice.into()), Ok(()));
    }
}
