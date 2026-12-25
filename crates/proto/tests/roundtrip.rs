//! Control plane messages survive a trip through JSON, and malformed ones are
//! rejected with the right JSON-RPC error.

use baud_proto::methods::{
    self, ApiDescribe, ApiDescribeParams, ApiList, ApiListResult, Framing, Hello, HelloParams,
    HelloResult, NoParams, Software,
};
use baud_proto::version::SUPPORTED;
use baud_proto::{
    ErrorCode, ErrorObject, Id, Message, Method, Notification, Outcome, Request, Response,
    VersionRange,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

#[track_caller]
fn roundtrip<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(value: &T) -> Value {
    let text = serde_json::to_string(value).unwrap();
    let back: T = serde_json::from_str(&text).unwrap();
    assert_eq!(&back, value, "{text}");
    serde_json::from_str(&text).unwrap()
}

fn hello_params() -> HelloParams {
    HelloParams {
        protocol: VersionRange { min: 0, max: 3 },
        client: Software {
            name: "baud-gtk".into(),
            version: "0.1.0".into(),
        },
        framing: Framing::Lines,
    }
}

#[test]
fn request_roundtrip_and_shape() {
    let req = Request::call::<Hello>(1, &hello_params());
    let v = roundtrip(&req);
    assert_eq!(
        v,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "server.hello",
            "params": {
                "protocol": {"min": 0, "max": 3},
                "client": {"name": "baud-gtk", "version": "0.1.0"}
            }
        })
    );
    assert_eq!(req.params::<Hello>().unwrap(), hello_params());

    let req = Request::call::<ApiList>("abc", &NoParams {});
    let v = roundtrip(&req);
    assert_eq!(v["id"], json!("abc"));
    assert_eq!(v["params"], json!({}));
}

#[test]
fn missing_params_read_as_empty_object() {
    let Message::Request(req) =
        Message::parse(r#"{"jsonrpc":"2.0","id":2,"method":"api.list"}"#).unwrap()
    else {
        panic!("not a request");
    };
    assert_eq!(req.params, None);
    assert_eq!(req.params::<ApiList>().unwrap(), NoParams {});
    // A method with required params reports them as invalid, not the
    // request.
    let err = req.params::<ApiDescribe>().unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidParams);
}

#[test]
fn notification_roundtrip() {
    let n = Notification::new::<ApiDescribe>(&ApiDescribeParams {
        method: "api.list".into(),
    });
    let v = roundtrip(&n);
    assert!(v.get("id").is_none());
    assert_eq!(n.params::<ApiDescribe>().unwrap().method, "api.list");
}

#[test]
fn response_roundtrip() {
    let ok = Response::result::<Hello>(
        Id::from(5),
        &HelloResult {
            protocol: 0,
            server: Software {
                name: "baud-server".into(),
                version: "0.1.0".into(),
            },
            scope: "full".into(),
            instance: Some("0193a1c2".into()),
        },
    );
    let v = roundtrip(&ok);
    assert!(v.get("error").is_none());
    assert_eq!(ok.clone().into_result::<Hello>().unwrap().protocol, 0);

    let null_ok = Response::ok("x".into(), Value::Null);
    let v = roundtrip(&null_ok);
    assert_eq!(v, json!({"jsonrpc": "2.0", "id": "x", "result": null}));

    let err = Response::error(
        Some(9.into()),
        ErrorObject::from_code(ErrorCode::UnsupportedVersion)
            .with_data(json!({"supported": {"min": 0, "max": 0}})),
    );
    let v = roundtrip(&err);
    assert_eq!(v["error"]["code"], json!(-32001));
    assert_eq!(
        err.clone().into_result::<Hello>().unwrap_err().code,
        ErrorCode::UnsupportedVersion
    );

    let parse_err = Response::error(None, ErrorObject::from_code(ErrorCode::ParseError));
    let v = roundtrip(&parse_err);
    assert_eq!(v["id"], Value::Null);
}

#[test]
fn response_with_wrong_result_type_is_internal_error() {
    let r = Response::ok(1.into(), json!({"methods": 3}));
    let e = r.into_result::<ApiList>().unwrap_err();
    assert_eq!(e.code, ErrorCode::InternalError);
}

#[test]
fn bad_responses_are_rejected() {
    for text in [
        r#"{"jsonrpc":"2.0","id":1}"#,
        r#"{"jsonrpc":"2.0","id":1,"result":1,"error":{"code":1,"message":"x"}}"#,
        r#"{"jsonrpc":"2.0","id":null,"result":1}"#,
        r#"{"jsonrpc":"2.0","id":1,"result":1,"extra":true}"#,
        r#"{"id":1,"result":1}"#,
    ] {
        assert!(
            serde_json::from_str::<Response>(text).is_err(),
            "accepted {text}"
        );
    }
}

#[test]
fn message_classification() {
    let cases = [
        (r#"{"jsonrpc":"2.0","id":1,"method":"api.list"}"#, "request"),
        (r#"{"jsonrpc":"2.0","method":"api.list"}"#, "notification"),
        (r#"{"jsonrpc":"2.0","id":1,"result":[]}"#, "response"),
        (
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}"#,
            "response",
        ),
    ];
    for (text, want) in cases {
        let m = Message::parse(text).unwrap();
        let got = match &m {
            Message::Request(_) => "request",
            Message::Notification(_) => "notification",
            Message::Response(_) => "response",
        };
        assert_eq!(got, want, "{text}");
        // Message's Serialize writes the inner message unchanged.
        let again: Value = serde_json::to_value(&m).unwrap();
        assert_eq!(again, serde_json::from_str::<Value>(text).unwrap());
        assert_eq!(serde_json::from_str::<Message>(text).unwrap(), m);
    }
}

#[test]
fn parse_errors_map_to_jsonrpc_codes() {
    let cases: &[(&str, ErrorCode, Option<Id>)] = &[
        ("{not json", ErrorCode::ParseError, None),
        ("[]", ErrorCode::InvalidRequest, None),
        ("3", ErrorCode::InvalidRequest, None),
        (
            r#"{"jsonrpc":"1.0","id":4,"method":"api.list"}"#,
            ErrorCode::InvalidRequest,
            Some(Id::from(4)),
        ),
        (
            r#"{"jsonrpc":"2.0","id":"q","method":"api.list","params":7}"#,
            ErrorCode::InvalidRequest,
            Some(Id::from("q")),
        ),
        (
            r#"{"jsonrpc":"2.0","id":1.5,"method":"api.list"}"#,
            ErrorCode::InvalidRequest,
            None,
        ),
        (
            r#"{"jsonrpc":"2.0","id":null,"method":"api.list"}"#,
            ErrorCode::InvalidRequest,
            None,
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"api.list","extra":0}"#,
            ErrorCode::InvalidRequest,
            Some(Id::from(1)),
        ),
    ];
    for (text, code, id) in cases {
        let (got_id, err) = Message::parse(text).unwrap_err();
        assert_eq!(err.code, *code, "{text}");
        assert_eq!(&got_id, id, "{text}");
        // The error is answerable.
        roundtrip(&Response::error(got_id, err));
    }
}

#[test]
fn error_codes() {
    for c in ErrorCode::ALL {
        assert_eq!(ErrorCode::from_code(c.code()), c);
        let v = serde_json::to_value(c).unwrap();
        assert_eq!(v, json!(c.code()));
        assert_eq!(serde_json::from_value::<ErrorCode>(v).unwrap(), c);
    }
    // Unknown codes survive.
    let e: ErrorObject = serde_json::from_str(r#"{"code":-32050,"message":"new"}"#).unwrap();
    assert_eq!(e.code, ErrorCode::Other(-32050));
    assert_eq!(serde_json::to_value(&e).unwrap()["code"], json!(-32050));

    // Baud's own codes stay in JSON-RPC's server-error range.
    for c in ErrorCode::ALL.into_iter().skip(5) {
        assert!((-32099..=-32000).contains(&c.code()), "{c:?}");
    }
    let mut codes: Vec<i32> = ErrorCode::ALL.iter().map(|c| c.code()).collect();
    codes.sort();
    codes.dedup();
    assert_eq!(codes.len(), ErrorCode::ALL.len(), "duplicate code");
}

/// The error table in spec/control-plane.md lists every code with its name.
#[test]
fn spec_lists_every_error_code() {
    let spec = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../spec/control-plane.md"
    ))
    .unwrap();
    for c in ErrorCode::ALL {
        let row = format!("| {} | `{}` |", c.code(), c.name());
        assert!(
            spec.contains(&row),
            "spec/control-plane.md lacks the row {row:?}"
        );
    }
}

#[test]
fn method_names_follow_the_rule() {
    for m in methods::all() {
        assert!(methods::is_valid_name(m.name), "{}", m.name);
    }
    for bad in [
        "hello",
        "Server.hello",
        "server..hello",
        "server.",
        ".x",
        "a.1b",
        "a.b-c",
    ] {
        assert!(!methods::is_valid_name(bad), "{bad}");
    }
    for good in ["session.new_split", "block.terminal.title", "api.list"] {
        assert!(methods::is_valid_name(good), "{good}");
    }
    let names: Vec<_> = methods::all().iter().map(|m| m.name).collect();
    let mut sorted = names.clone();
    sorted.dedup();
    assert_eq!(names, sorted, "methods::all() must be sorted and unique");
}

#[test]
fn api_list_covers_every_method() {
    let list = ApiListResult {
        methods: methods::all().iter().map(|m| m.summary()).collect(),
    };
    let names: Vec<_> = list.methods.iter().map(|m| m.name.as_str()).collect();
    for name in [Hello::NAME, ApiList::NAME, ApiDescribe::NAME] {
        assert!(names.contains(&name));
        assert!(methods::find(name).is_some());
    }
    assert!(methods::find("nope.nope").is_none());
    roundtrip(&list);
}

#[test]
fn version_negotiation() {
    let r = |min, max| VersionRange { min, max };
    assert_eq!(r(0, 3).negotiate(r(2, 5)), Some(3));
    assert_eq!(r(2, 5).negotiate(r(0, 3)), Some(3));
    assert_eq!(r(0, 1).negotiate(r(2, 3)), None);
    assert_eq!(r(4, 4).negotiate(r(4, 4)), Some(4));
    assert_eq!(r(3, 1).negotiate(r(0, 9)), None);
    assert_eq!(
        SUPPORTED.negotiate(SUPPORTED),
        Some(baud_proto::PROTOCOL_VERSION)
    );
}

#[test]
fn outcome_is_exposed() {
    let r = Response::ok(1.into(), json!(1));
    assert!(matches!(r.outcome, Outcome::Result(_)));
}

/// Structs decode only from objects, as the schemas say, never from serde's
/// positional arrays, at any depth and on every decode path.
#[test]
fn positional_arrays_are_rejected() {
    let call = |params: Value| -> Request {
        serde_json::from_value(json!({
            "jsonrpc": "2.0", "id": 1, "method": "x", "params": params
        }))
        .unwrap()
    };

    let err = call(json!(["server.hello"]))
        .params::<ApiDescribe>()
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidParams);

    let nested = json!({"protocol": [0, 0], "client": {"name": "a", "version": "b"}});
    let err = call(nested).params::<Hello>().unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidParams);

    // The object forms still work.
    assert!(
        call(serde_json::to_value(hello_params()).unwrap())
            .params::<Hello>()
            .is_ok()
    );

    // Results: `[[]]` is not an ApiListResult, nor `{"methods": [["a","b"]]}`.
    for bad in [json!([[]]), json!({"methods": [["a", "b"]]})] {
        let e = Response::ok(1.into(), bad)
            .into_result::<ApiList>()
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::InternalError);
    }

    // Envelopes, read directly or through Message.
    let positional_error = r#"{"jsonrpc":"2.0","id":1,"error":[-32600,"x"]}"#;
    assert!(serde_json::from_str::<Response>(positional_error).is_err());
    assert!(Message::parse(positional_error).is_err());
    assert!(serde_json::from_str::<Request>(r#"["2.0",1,"api.list"]"#).is_err());
    assert!(serde_json::from_str::<Notification>(r#"["2.0","api.list"]"#).is_err());
    assert!(serde_json::from_str::<ErrorObject>(r#"[-32600,"x"]"#).is_err());
}

#[test]
fn response_id_is_required_even_for_errors() {
    let text = r#"{"jsonrpc":"2.0","error":{"code":-32700,"message":"x"}}"#;
    assert!(serde_json::from_str::<Response>(text).is_err());
    assert!(Message::parse(text).is_err());
    // An explicit null is fine for an error.
    let text = r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"x"}}"#;
    assert!(serde_json::from_str::<Response>(text).is_ok());
}

#[test]
fn null_error_is_not_a_missing_error() {
    for text in [
        r#"{"jsonrpc":"2.0","id":1,"result":1,"error":null}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":null}"#,
    ] {
        assert!(
            serde_json::from_str::<Response>(text).is_err(),
            "accepted {text}"
        );
    }
}

#[test]
fn null_error_data_survives_a_round_trip() {
    let e = ErrorObject::from_code(ErrorCode::InternalError).with_data(Value::Null);
    let v = roundtrip(&e);
    assert_eq!(v["data"], Value::Null);
    assert!(v.as_object().unwrap().contains_key("data"));

    let missing: ErrorObject = serde_json::from_str(r#"{"code":1,"message":"x"}"#).unwrap();
    assert_eq!(missing.data, None);
    roundtrip(&Response::error(Some(1.into()), e));
}

#[test]
fn error_data_decodes_from_objects_only() {
    use baud_proto::methods::UnsupportedVersionData;
    let err = |data: Value| ErrorObject::from_code(ErrorCode::UnsupportedVersion).with_data(data);

    let ok = err(json!({"supported": {"min": 1, "max": 2}}));
    let data: UnsupportedVersionData = ok.data_as().unwrap().unwrap();
    assert_eq!(data.supported, VersionRange { min: 1, max: 2 });

    for bad in [json!({"supported": [1, 2]}), json!([{"min": 1, "max": 2}])] {
        assert!(
            err(bad)
                .data_as::<UnsupportedVersionData>()
                .unwrap()
                .is_err()
        );
    }
    let none = ErrorObject::from_code(ErrorCode::UnsupportedVersion);
    assert!(none.data_as::<UnsupportedVersionData>().is_none());
}
