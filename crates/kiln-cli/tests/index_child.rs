//! `rusty index serve` as Kiln runs it: spawned through the supervisor (ledger kind Indexer),
//! fed a malformed jar, still answering, and gone from the ledger after shutdown.

use std::fs;
use std::time::Duration;

use kiln_index::serve::Client;
use kiln_proc::{Kind, Supervisor};
use serde_json::json;

#[test]
fn child_survives_a_malformed_jar_and_is_in_the_ledger() {
    let dir = std::env::temp_dir().join(format!("kiln-index-child-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("src/a")).unwrap();
    fs::write(dir.join("src/a/Main.kt"), "package a\n\nclass MainActivity\n").unwrap();
    fs::write(dir.join("bad.jar"), b"PK\x05\x06 truncated").unwrap();
    fs::write(dir.join("bad.aar"), [0u8; 64]).unwrap();

    let sup = Supervisor::open(dir.join("ledger.json")).unwrap();
    let mut c = Client::spawn(&sup, env!("CARGO_BIN_EXE_rusty").as_ref()).unwrap();
    let pid = c.pid();
    assert!(sup.entries().iter().any(|e| e.pid == pid && e.kind == Kind::Indexer));

    let r = c.call("open", json!({ "roots": [dir.join("src")], "jars": [dir.join("bad.jar"), dir.join("bad.aar")], "cache_dir": dir.join("cache") })).unwrap();
    assert_eq!(r["report"]["errors"].as_array().unwrap().len(), 2, "{r}");
    let hits = c.call("complete", json!({ "prefix": "MAc" })).unwrap();
    assert_eq!(hits["items"][0]["fqn"], "a.MainActivity");
    assert_eq!(hits["items"][0]["source"], "index");
    assert!(c.call("nope", json!({})).is_err());

    c.shutdown(&sup);
    assert!(!sup.entries().iter().any(|e| e.pid == pid));
    assert!(kiln_proc::start_time(pid).is_none(), "the child exited");
    sup.shutdown(Duration::from_secs(3));
    fs::remove_dir_all(&dir).unwrap();
}
