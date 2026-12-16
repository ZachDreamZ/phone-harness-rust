use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

#[test]
fn mcp_diagnostics_distinguish_an_unreachable_daemon_from_an_empty_list() {
    let binary = env!("CARGO_BIN_EXE_phone_harness_rust");
    // Port zero cannot reach a real ADB daemon. The CLI path cannot exist under a file.
    let mut child = Command::new(binary)
        .env("ADB_SERVER_SOCKET", "tcp:127.0.0.1:0")
        .env(
            "PHONE_HARNESS_ADB",
            std::path::Path::new(binary).join("adb"),
        )
        .env("PHONE_HARNESS_SERIAL", "MISSING")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut request = |id: u32, method: &str, params: Value| {
        let message = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params});
        writeln!(input, "{message}").unwrap();
        let reply: Value = serde_json::from_str(&output.next().unwrap().unwrap()).unwrap();
        assert_eq!(reply["id"], id);
        assert!(reply.get("error").is_none(), "{reply}");
        if method == "initialize" {
            writeln!(
                input,
                r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#
            )
            .unwrap();
        }
        reply["result"].clone()
    };

    let init = request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "clientInfo": {"name":"diagnostics-test","version":"1"},
            "capabilities": {}
        }),
    );
    assert!(init["capabilities"]["tools"].is_object());
    assert_eq!(init["serverInfo"]["name"], "phone-harness-rust");
    assert_eq!(init["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
    let tools = request(2, "tools/list", json!({}));
    let mut call = |id, name: &str| -> Value {
        assert!(
            tools["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == name)
        );
        let result = request(id, "tools/call", json!({"name":name, "arguments":{}}));
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    let listing = call(3, "phone_list_devices");
    assert_eq!(listing["status"], "error");
    assert!(
        listing["message"]
            .as_str()
            .unwrap()
            .contains("adb devices -l")
    );
    let health = call(4, "phone_health_check");
    assert_eq!(health["status"], "success");
    assert_eq!(health["result"]["version"], init["serverInfo"]["version"]);
    assert_eq!(health["result"]["is_connected"], false);
    assert_eq!(health["result"]["device_id"], "MISSING");
    assert!(health["result"]["connection_error"].is_string());
    drop(input);
    assert!(child.wait().unwrap().success());
}
