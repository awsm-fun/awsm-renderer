//! Wire-encoding regression guard.
//!
//! `EditorCommand` is internally tagged (`#[serde(tag = "cmd")]`), and serde
//! CANNOT serialize an internally-tagged newtype variant whose payload is a
//! sequence — which is exactly `EditorCommand::Batch(Vec<EditorCommand>)`.
//! The ws writer (`src/ws.rs`) silently drops frames that fail to serialize,
//! so a `Request::Dispatch(EditorCommand::Batch(..))` never reaches the tab
//! and the caller burns the full request timeout (the original
//! `insert_instancer{mesh}` bug). `Batch` is an IN-PROCESS grouping only;
//! anything crossing the wire must ride `Request::DispatchBatch` instead.

use awsm_renderer_editor_protocol::{EditorCommand, NodeId, Request};

/// `Batch` does not survive the wire — pin the failure so nobody "fixes" a
/// timeout by wrapping commands in it again.
#[test]
fn batch_command_is_not_wire_serializable() {
    let cmd = EditorCommand::Batch(vec![EditorCommand::Delete { id: NodeId::new() }]);
    let err = serde_json::to_string(&Request::Dispatch(cmd));
    assert!(
        err.is_err(),
        "EditorCommand::Batch unexpectedly serialized — if serde/the tagging \
         changed, insert_instancer can go back to a single Batch dispatch"
    );
}

/// The supported wire form for atomic multi-command steps.
#[test]
fn dispatch_batch_request_is_wire_serializable() {
    let cmds = vec![
        EditorCommand::Delete { id: NodeId::new() },
        EditorCommand::Delete { id: NodeId::new() },
    ];
    let txt = serde_json::to_string(&Request::DispatchBatch(cmds)).expect("must serialize");
    let back: Request = serde_json::from_str(&txt).expect("must round-trip");
    assert!(matches!(back, Request::DispatchBatch(v) if v.len() == 2));
}

/// The two names of `transparency` that docs/mcp-parity.md gives, and undo's way
/// back. Left out, it changes nothing.
#[test]
fn transparency_has_the_documented_json() {
    use awsm_renderer_editor_protocol::TransparencyConfig;

    let read = |json: serde_json::Value| serde_json::from_value::<EditorCommand>(json).unwrap();
    for (json, expected) in [
        (
            serde_json::json!("sorted"),
            Some(TransparencyConfig::Sorted),
        ),
        (
            serde_json::json!("weighted_blended"),
            Some(TransparencyConfig::WeightedBlended),
        ),
        (serde_json::Value::Null, None),
    ] {
        let command = read(serde_json::json!({ "cmd": "set_post_process", "transparency": json }));
        let command = read(serde_json::to_value(&command).unwrap());
        assert!(matches!(
            command,
            EditorCommand::SetPostProcess { transparency, bloom: None, .. }
                if transparency == expected
        ));
    }
}

/// The JSON of the colour LUT's command fields, as docs/mcp-parity.md gives it.
#[test]
fn color_lut_fields_have_the_documented_json() {
    use awsm_renderer_editor_protocol::{ColorLutChoice, ColorLutSource};

    let id = "3f0c1b9e-5d0e-4b43-9d3e-0a5a6c1f7d21";
    let read = |json: serde_json::Value| serde_json::from_value::<EditorCommand>(json).unwrap();
    for (json, expected) in [
        (serde_json::json!("none"), ColorLutChoice::None),
        (
            serde_json::json!({ "asset": id }),
            ColorLutChoice::Asset(serde_json::from_value(serde_json::json!(id)).unwrap()),
        ),
    ] {
        let command = read(serde_json::json!({ "cmd": "set_post_process", "grade_lut": json }));
        // Back and forth, as undo sends it.
        let command = read(serde_json::to_value(&command).unwrap());
        assert!(matches!(
            command,
            EditorCommand::SetPostProcess { grade_lut: Some(found), grade_shader: None, .. }
                if found == expected
        ));
    }
    for (json, expected) in [
        (
            serde_json::json!({ "cube": "LUT_3D_SIZE 2" }),
            ColorLutSource::Cube("LUT_3D_SIZE 2".to_string()),
        ),
        (
            serde_json::json!({ "url": "https://example.com/a.cube" }),
            ColorLutSource::Url("https://example.com/a.cube".to_string()),
        ),
    ] {
        let command =
            read(serde_json::json!({ "cmd": "import_color_lut", "id": id, "source": json }));
        assert!(matches!(
            command,
            EditorCommand::ImportColorLut { source, name: None, .. } if source == expected
        ));
    }
}
