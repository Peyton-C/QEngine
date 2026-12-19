//! The CLI's machine contract: one versioned JSON document per request on
//! stdout, stable error codes, and exit codes that follow the status.

mod common;

use common::Root;
use serde_json::Value;
use std::collections::BTreeMap;

fn check_envelope(v: &Value, operation: &str) {
    assert_eq!(v["api_version"], 1);
    assert!(v["qengine_version"].is_string());
    assert_eq!(v["operation"], operation);
    let ok = v["status"] == "ok";
    assert_eq!(ok, v["result"].is_object(), "{v}");
    assert_eq!(!ok, v["error"].is_object(), "{v}");
}

#[test]
fn successes() {
    let root = Root::new();
    root.add_fixture("modern-arm64", "m");
    let none = BTreeMap::new();
    for (args, op, id) in [
        (vec!["version"], "version", Value::Null),
        (vec!["product", "list"], "product.list", Value::Null),
        (vec!["product", "inspect", "JP24"], "product.inspect", "JP24".into()),
        (vec!["instance", "list"], "instance.list", Value::Null),
        (vec!["instance", "inspect", "m"], "instance.inspect", "m".into()),
        (vec!["inspect", "m"], "instance.inspect", "m".into()),
    ] {
        let (code, v) = root.qengine_json(&args, &none);
        assert_eq!(code, 0, "{v}");
        check_envelope(&v, op);
        assert_eq!(v["id"], id);
    }
    let (_, v) = root.qengine_json(&["product", "inspect", "JP22"], &none);
    let p = &v["result"]["product"];
    assert_eq!((p["arch"].as_str(), p["displays"].as_u64()), (Some("arm64"), Some(3)));
    assert_eq!(p["support"]["mapped"], true);
    assert_eq!(v["result"]["family"]["builder"], "build_arm64_rootfs.sh");
    let (_, v) = root.qengine_json(&["product", "inspect", "RMZ2"], &none);
    assert_eq!(v["result"]["product"]["support"]["builder_default"], true);
}

#[test]
fn errors_are_stable() {
    let root = Root::new();
    let none = BTreeMap::new();
    for (args, op, status, code, exit) in [
        (
            vec!["inspect", "nope"],
            "instance.inspect",
            "invalid_request",
            "instance_not_found",
            2,
        ),
        (
            vec!["inspect", "../etc"],
            "instance.inspect",
            "invalid_request",
            "invalid_instance_name",
            2,
        ),
        (
            vec!["inspect", ".."],
            "instance.inspect",
            "invalid_request",
            "invalid_instance_name",
            2,
        ),
        (
            vec!["product", "inspect", "XX99"],
            "product.inspect",
            "invalid_request",
            "unknown_product",
            2,
        ),
        (
            vec!["firmware", "inspect", "/nonexistent.img"],
            "firmware.inspect",
            "invalid_request",
            "firmware_not_found",
            2,
        ),
        (vec!["frobnicate"], "cli", "invalid_request", "invalid_arguments", 2),
        (vec!["inspect"], "cli", "invalid_request", "invalid_arguments", 2),
        (
            vec!["inspect", "x", "--gl", "--no-gl"],
            "cli",
            "invalid_request",
            "invalid_arguments",
            2,
        ),
    ] {
        let (c, v) = root.qengine_json(&args, &none);
        check_envelope(&v, op);
        assert_eq!(
            (v["status"].as_str(), v["error"]["code"].as_str(), c),
            (Some(status), Some(code), exit),
            "{args:?}: {v}"
        );
        assert!(v["error"]["message"].as_str().is_some_and(|m| !m.is_empty()));
    }
}

#[test]
fn a_missing_root_is_an_error() {
    let out = std::process::Command::new(common::qengine())
        .args(["--root", "/nonexistent", "instance", "list", "--json"])
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(v["error"]["code"], "repo_not_found");
}

#[test]
fn human_output_goes_to_the_right_stream() {
    let root = Root::new();
    root.add_fixture("modern-arm64", "m");
    let none = BTreeMap::new();
    let ok = root.qengine(&["inspect", "m"], &none);
    assert_eq!(ok.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&ok.stdout).contains("instance  m (ready)"));
    assert!(ok.stderr.is_empty());
    let err = root.qengine(&["inspect", "nope"], &none);
    assert_eq!(err.status.code(), Some(2));
    assert!(err.stdout.is_empty());
    assert!(String::from_utf8_lossy(&err.stderr).starts_with("error[instance_not_found]"));
}

#[test]
fn firmware_headers_are_read() {
    let root = Root::new();
    // An AZ0x header naming two products, as the Prime 4 G2 and SYSTEM ONE
    // updates carry, with a rootfs partition and no payload.
    let mut strings = b"\0SNAPSHOT-1\0Test Image\0JP24\0RMZ2\0rootfs\0".to_vec();
    while strings.len() % 4 != 0 {
        strings.push(0);
    }
    let (so, sl) = (0x38u32, strings.len() as u32);
    let devices = so + sl;
    let parts = devices + 16;
    let end = parts + 0x40;
    let mut img = Vec::new();
    img.extend_from_slice(b"AZ0x");
    for v in [1u32, 0, so, so, devices, parts, end, sl] {
        img.extend_from_slice(&v.to_le_bytes());
    }
    img.extend_from_slice(&[2, 0, 1, 0]);
    img.extend_from_slice(&[0; 8]);
    img.extend_from_slice(&1u32.to_le_bytes());
    img.extend_from_slice(&12u32.to_le_bytes());
    img.extend_from_slice(&strings);
    for name in [23u32, 28] {
        img.extend_from_slice(&0u32.to_le_bytes());
        img.extend_from_slice(&name.to_le_bytes());
    }
    let mut part = b"PART".to_vec();
    part.extend_from_slice(&[0; 4]);
    part.extend_from_slice(&(end as u64).to_le_bytes());
    part.extend_from_slice(&0u64.to_le_bytes());
    part.extend_from_slice(&33u32.to_le_bytes());
    part.extend_from_slice(&0u32.to_le_bytes());
    part.extend_from_slice(&[0; 32]);
    img.extend_from_slice(&part);
    let path = root.path().join("PRIME4G2-9.9.9-Update.img");
    std::fs::write(&path, &img).unwrap();
    let (code, v) = root.qengine_json(
        &["firmware", "inspect", path.to_str().unwrap(), "--digest"],
        &BTreeMap::new(),
    );
    assert_eq!(code, 0, "{v}");
    let r = &v["result"];
    assert_eq!(r["container"]["format"], "az0x");
    assert_eq!(r["container"]["build_tag"], "SNAPSHOT-1");
    assert_eq!(r["container"]["product_codes"], serde_json::json!(["JP24", "RMZ2"]));
    assert_eq!(r["container"]["has_rootfs"], true);
    let targets: Vec<(&str, &str)> = r["targets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| (t["product"].as_str().unwrap(), t["evidence"].as_str().unwrap()))
        .collect();
    assert_eq!(targets, [("JP24", "container"), ("RMZ2", "container")]);
    assert_eq!(r["release"]["version"], "9.9.9");
    assert_eq!(r["release"]["source"], "filename");
    assert_eq!(r["sha256"].as_str().map(str::len), Some(64));

    let junk = root.path().join("junk.bin");
    std::fs::write(&junk, b"not firmware").unwrap();
    let (code, v) = root.qengine_json(&["firmware", "inspect", junk.to_str().unwrap()], &BTreeMap::new());
    assert_eq!(code, 0);
    assert_eq!(v["result"]["container"]["format"], "unknown");
    assert!(!v["result"]["warnings"].as_array().unwrap().is_empty());
}
