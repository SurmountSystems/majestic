use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use majestic::acp::{handle_value, methods_listed_in_doc};
use majestic::ingest::ingest;
use majestic::rpc::{INVALID_PARAMS, LOCAL_FUNCTION_METHODS, RpcContext};
use majestic::scoped_archive_path;
use serde_json::{Value, json};

fn test_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("majestic-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn operator_memex() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").expect("HOME is set")).join("memex")
}

fn write_lower_case_export(dir: &Path) -> PathBuf {
    let export = dir.join("lower.json");
    fs::write(
        &export,
        r#"{"conversations":[{"conversation":{"id":"lower-1","title":"lower archive"},"responses":[{"response":{"_id":"r-0","conversation_id":"lower-1","message":"catfooding the lower-case archive.","sender":"assistant"}}]}],"media_posts":[],"projects":[],"tasks":[]}"#,
    )
    .expect("write lower-case export");
    export
}

#[test]
fn acp_methods_match_documented_local_functions() {
    let path = PathBuf::from(env!("MAJESTIC_WORKSPACE_DIR")).join("docs/local-functions.md");
    let doc =
        fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    let documented = methods_listed_in_doc(&doc);
    assert!(
        !documented.is_empty(),
        "docs/local-functions.md must list ACP methods"
    );
    let dispatched: BTreeSet<&str> = LOCAL_FUNCTION_METHODS.iter().copied().collect();
    for method in &documented {
        assert!(
            dispatched.contains(method.as_str()),
            "docs list ACP method {method} but it has no dispatch method"
        );
    }
    for method in LOCAL_FUNCTION_METHODS {
        assert!(
            documented.iter().any(|listed| listed == method),
            "ACP dispatches {method} but docs/local-functions.md has no row"
        );
    }
}

#[test]
fn acp_ingest_without_inputs_errors_like_cli_bare_ingest() {
    let home = test_dir("acp-ingest-empty");
    assert!(
        !home.starts_with(operator_memex()),
        "tests must not ingest into the operator memex directory"
    );
    let ctx = RpcContext::new(&home);
    for params in [json!({}), json!({ "inputs": [] })] {
        let resp = handle_value(
            &ctx,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "ingest",
                "params": params
            }),
        )
        .expect("ACP ingest is a request");
        let err = resp
            .error
            .as_ref()
            .expect("empty ACP ingest must be a JSON-RPC error");
        assert_eq!(
            err.code, INVALID_PARAMS,
            "empty ACP ingest must be InvalidParams, got {err:?}"
        );
        assert!(
            err.message.contains("memex update"),
            "empty ACP ingest must name memex update, got {}",
            err.message
        );
        assert!(
            err.message.contains("--scan-home"),
            "empty ACP ingest must name --scan-home, got {}",
            err.message
        );
        assert!(
            resp.result.is_none(),
            "JSON-RPC error must not include a result"
        );
    }
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn acp_search_omitted_ignore_case_follows_config_default_true() {
    let home = test_dir("acp-search-ignore-case-default");
    assert!(
        !home.starts_with(operator_memex()),
        "tests must not ingest into the operator memex directory"
    );
    let grok =
        scoped_archive_path(&home.join("memex"), "agents/grok", "fixture").expect("grok scope");
    ingest(&grok, &[write_lower_case_export(&home)]).expect("ingest lower-case archive");
    let ctx = RpcContext::new(&home);
    assert!(
        ctx.config.search.ignore_case,
        "crate defaults must ignore case"
    );
    let resp = handle_value(
        &ctx,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "search",
            "params": {
                "pattern": "Catfooding"
            }
        }),
    )
    .expect("ACP search is a request");
    let result: &Value = resp.result.as_ref().expect("search must succeed");
    assert!(
        resp.error.is_none(),
        "search must not be a JSON-RPC error, got {:?}",
        resp.error
    );
    let hits = result["hits"].as_array().expect("hits array");
    assert!(
        !hits.is_empty(),
        "omitted ignore_case must fold Catfooding onto catfooding, got {result}"
    );
    for hit in hits {
        assert!(
            hit["snippet"]
                .as_str()
                .expect("snippet")
                .contains("catfooding"),
            "snippet must show the stored lower-case word, got {:?}",
            hit["snippet"]
        );
    }
    let _ = fs::remove_dir_all(&home);
}
