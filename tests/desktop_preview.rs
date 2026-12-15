//! Check the example that drives the design preview against the real mailbox reader.
#[path = "../src/link/protocol.rs"]
mod protocol;

use protocol::{Body, Message};
use serde_json::Value;

#[test]
fn preview_uses_one_mailbox_session() {
    let (_, html) = include_str!("../desktop/preview/index.html")
        .split_once("id=\"exchange\">")
        .unwrap();
    let (example, _) = html.split_once("</script>").unwrap();
    let messages: Vec<Value> = serde_json::from_str(example).unwrap();
    for value in &messages {
        let message = Message::parse(&value.to_string()).unwrap();
        assert_eq!(message.v, protocol::VERSION);
        assert_eq!(message.e, messages[0]["e"]);
        if let Body::Hello(hello) = &message.body {
            assert!(protocol::fits(&hello.instructions, &hello.tools));
        }
        let encoded: Value = serde_json::from_str(&protocol::ascii(&message)).unwrap();
        assert_eq!(&encoded, value);
    }

    let [
        hello,
        waiting,
        state,
        beat,
        ready,
        ack,
        turn,
        action,
        result,
        reply,
    ] = messages.as_slice()
    else {
        panic!("expected the first conversation");
    };
    assert_eq!(hello["t"], "hello");
    assert_eq!(waiting["error"]["code"], "not_ready");
    assert_eq!(state["ack"], waiting["s"]);
    assert_eq!(beat["t"], "status");
    assert_eq!(beat["b"], waiting["b"]);
    assert_eq!(beat["ack"], state["s"]);
    assert_eq!(ready["b"], waiting["b"]);
    assert!(ready["s"].as_u64().unwrap() > waiting["s"].as_u64().unwrap());
    assert_eq!(ready["text"], true);
    assert_eq!(ack["ack"], ready["s"]);
    assert_eq!(turn["offered"][0], action["name"]);
    assert_eq!(action["turn"], turn["id"]);
    assert_eq!(result["call"], action["call"]);
    assert_eq!(result["status"], "done");
    assert_eq!(reply["turn"], turn["id"]);
    assert_eq!(reply["final"], true);
}
