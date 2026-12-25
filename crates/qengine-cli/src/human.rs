//! Text output, rendered from the same result the JSON carries so the two cannot
//! disagree. Results go to stdout, errors to stderr.

use qengine_core::envelope::Envelope;
use serde_json::Value;
use std::io::Write;

fn s(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "-".into(),
        other => other.to_string(),
    }
}

fn size(v: &Value) -> String {
    v.as_u64().map_or_else(|| "-".into(), qengine_core::store::human_bytes)
}

/// Whether a layer or snapshot can be used, in a word or a problem.
fn entry_state(e: &Value) -> String {
    if let Some(user) = e["in_use_by"].as_str() {
        return format!("used by {user}");
    }
    match e["problems"][0]["message"].as_str() {
        Some(why) => format!("unusable: {why}"),
        None if e["locked"] == true => "in use".into(),
        None => "usable".into(),
    }
}

fn entry(r: &Value) {
    println!("name      {} of {}", s(&r["name"]), s(&r["instance"]));
    println!("directory {}", s(&r["directory"]));
    println!("made      {}", s(&r["created_at"]));
    let o = &r["origin"];
    if let Some(session) = o["session"].as_str() {
        let from = o["snapshot"].as_str().or(o["restored_from"].as_str());
        println!(
            "origin    session {session}{}",
            from.map(|n| format!(", snapshot {n}")).unwrap_or_default()
        );
    }
    println!("size      {}", size(&r["size_bytes"]));
    for d in r["drives"].as_array().into_iter().flatten() {
        println!(
            "drive     {} {}{}",
            s(&d["serial"]),
            s(&d["path"]),
            if d["read_only"] == true { ", read-only" } else { "" }
        );
    }
    if let Some(ms) = r["timing"]["paused_ms"].as_u64() {
        println!("paused    {ms} ms, copied by {}", s(&r["timing"]["copy_method"]));
    }
    if let Some(why) = r["baseline_problem"].as_str() {
        println!("baseline  none: {why}");
    }
    if let Some(c) = r["copy"].as_object() {
        println!(
            "a restore needs {} of {} free ({})",
            size(&c["needed_bytes"]),
            size(&c["available_bytes"]),
            s(&c["method"])
        );
    }
    println!("state     {}", entry_state(r));
    for p in r["problems"].as_array().into_iter().flatten().skip(1) {
        println!("          {}", s(&p["message"]));
    }
    notes("warning", &r["drive_problems"]);
}

fn sourced(v: &Value) -> String {
    format!("{} ({})", s(&v["value"]), s(&v["source"]))
}

fn notes(label: &str, list: &Value) {
    for n in list.as_array().into_iter().flatten() {
        println!("{label:<9} {}", s(&n["message"]));
    }
}

pub fn print(env: &Envelope) {
    if let Some(err) = &env.error {
        // `exec ... | head` got what it wanted.
        if err.code == qengine_core::guest::OUTPUT_CLOSED {
            return;
        }
        // A closed stderr is no reason to panic, which would change the exit code.
        let mut to = std::io::stderr();
        let _ = writeln!(to, "error[{}]: {}", err.code, err.message);
        if let Some(Value::Array(errors)) = err.details.as_ref().and_then(|d| d.get("errors")) {
            for e in errors.iter().skip(1) {
                let _ = writeln!(to, "  line {}:{}: {}", s(&e["line"]), s(&e["column"]), s(&e["message"]));
            }
        }
        // What was sent before it failed may be what the warning is about.
        if let Some(Value::Array(warnings)) = err.details.as_ref().and_then(|d| d.get("warnings")) {
            for w in warnings {
                let _ = writeln!(
                    to,
                    "warning   {}",
                    w.as_str().map_or_else(|| s(&w["message"]), str::to_string)
                );
            }
        }
        return;
    }
    let Some(r) = &env.result else { return };
    match env.operation.as_str() {
        "version" => println!("qengine {} (API {})", s(&r["qengine_version"]), s(&r["api_version"])),
        "host.probe" => host_probe(r),
        "instance.push" => pushed(r),
        "tunnel" => println!("{} {} at {}", s(&env.id.clone().into()), s(&r["to"]), s(&r["endpoint"])),
        "instance.remove" => println!("removed   {}", s(&r["removed"])),
        "product.list" => {
            for p in r["products"].as_array().into_iter().flatten() {
                println!(
                    "{:<6} {:<11} {:<6} {:<7} {:<26} {}",
                    s(&p["code"]),
                    s(&p["family"]),
                    s(&p["arch"]),
                    s(&p["soc"]),
                    s(&p["name"]),
                    p["support"]["booted"]
                        .as_array()
                        .map(|b| b.iter().map(s).collect::<Vec<_>>().join(", "))
                        .filter(|b| !b.is_empty())
                        .unwrap_or_else(|| "not booted".into())
                );
            }
        }
        "product.inspect" => {
            let p = &r["product"];
            println!("{} {}", s(&p["code"]), s(&p["name"]));
            println!("family    {} on {} ({})", s(&p["family"]), s(&p["arch"]), s(&p["soc"]));
            println!("builder   {}", s(&p["support"]["builder"]));
            let list = |v: &Value| v.as_array().into_iter().flatten().map(s).collect::<Vec<_>>().join(", ");
            let app = &p["support"]["application"];
            if app.is_null() {
                println!("runs      not recorded");
            } else {
                println!("runs      {} from {}", list(&app["executables"]), list(&app["units"]));
            }
            println!("displays  {}", s(&p["displays"]));
            println!("signed    {}", s(&p["signed"]));
            let booted: Vec<String> = p["support"]["booted"].as_array().into_iter().flatten().map(s).collect();
            println!(
                "booted    {}",
                if booted.is_empty() {
                    "none recorded".into()
                } else {
                    booted.join(", ")
                }
            );
        }
        "firmware.inspect" => {
            let c = &r["container"];
            println!("file      {} ({} bytes)", s(&r["path"]), s(&r["size"]));
            println!(
                "container {}{}",
                s(&c["format"]),
                c["build_tag"].as_str().map(|t| format!(", {t}")).unwrap_or_default()
            );
            if let Some(d) = c["description"].as_str() {
                println!("describes {d}");
            }
            for t in r["targets"].as_array().into_iter().flatten() {
                println!(
                    "target    {} {} ({} {}, from the {})",
                    s(&t["product"]),
                    s(&t["name"]),
                    s(&t["family"]),
                    s(&t["arch"]),
                    s(&t["evidence"])
                );
            }
            if let Some(rel) = r["release"].as_object() {
                let beta = rel
                    .get("beta")
                    .and_then(Value::as_u64)
                    .map(|b| format!(" beta {b}"))
                    .unwrap_or_default();
                println!("release   {}{beta} (from the file name)", s(&rel["version"]));
            }
            if let Some(h) = r["sha256"].as_str() {
                println!("sha256    {h}");
            }
            for u in r["unknowns"].as_array().into_iter().flatten() {
                println!("unknown   {}", s(u));
            }
            for w in r["warnings"].as_array().into_iter().flatten() {
                println!("warning   {}", s(w));
            }
        }
        "instance.list" => {
            for i in r["instances"].as_array().into_iter().flatten() {
                println!(
                    "{:<24} {:<10} {:<10} {:<6} {:<6} ssh={}{}",
                    s(&i["name"]),
                    s(&i["state"]),
                    s(&i["device"]),
                    s(&i["arch"]),
                    s(&i["product_code"]),
                    s(&i["ssh_port"]),
                    i["vnc_port"].as_u64().map(|p| format!(" vnc={p}")).unwrap_or_default()
                );
            }
            notes("warning", &r["warnings"]);
        }
        "instance.inspect" => {
            instance(r);
            uninstrumented(&r["uninstrumented"]);
        }
        "session.wait" if r.get("stable").is_some() => println!(
            "stable    {} ms, {}x{} via {}, {} frames, {} changes, {:.0}% lit{}, waited {} ms",
            s(&r["still_ms"]),
            s(&r["width"]),
            s(&r["height"]),
            s(&r["source"]),
            s(&r["frames"]),
            s(&r["changes"]),
            r["lit_fraction"].as_f64().unwrap_or(0.0) * 100.0,
            if r["dark"] == true { " (dark)" } else { "" },
            s(&r["waited_ms"])
        ),
        "input.controls" => {
            println!("panel     {} over {}", s(&r["product"]), s(&r["surface"]));
            for c in r["controls"].as_array().into_iter().flatten() {
                let on: Vec<String> = c["checked"].as_array().into_iter().flatten().map(s).collect();
                println!(
                    "{:<16} {:<6} {}",
                    s(&c["name"]),
                    s(&c["action"]),
                    if on.is_empty() {
                        "never checked".to_string()
                    } else {
                        format!("checked on {}", on.join(", "))
                    }
                );
            }
        }
        op if op.starts_with("input.") => {
            // What is not known is said to be, with why.
            let known = |key: &str| match r[key].as_bool() {
                Some(true) => "yes".to_string(),
                Some(false) => "no".to_string(),
                None => format!("not known ({})", s(&r[format!("{key}_why").as_str()])),
            };
            if let Some(line) = r["line"].as_str() {
                println!("line      {line}, to {}", s(&r["surface"]));
            } else {
                println!(
                    "touch     {},{} to {},{} on {}x{} over {}",
                    s(&r["from"]["x"]),
                    s(&r["from"]["y"]),
                    s(&r["to"]["x"]),
                    s(&r["to"]["y"]),
                    s(&r["width"]),
                    s(&r["height"]),
                    s(&r["transport"])
                );
            }
            println!("sent      {}", known("sent"));
            println!("accepted  {}", known("accepted"));
            println!("observed  {}", known("observed"));
            for w in r["warnings"].as_array().into_iter().flatten() {
                println!("warning   {}", s(w));
            }
        }
        "session.wait" if r.get("id").is_none() => {
            if let Some(b) = r["boot_id"].as_str() {
                println!("boot      {b}");
            }
            if let Some(p) = r["probe"].as_object() {
                println!(
                    "unit      {} {}/{}, {} restarts",
                    p.get("unit").map(s).unwrap_or_default(),
                    p.get("active_state").map(s).unwrap_or_default(),
                    p.get("sub_state").map(s).unwrap_or_default(),
                    p.get("n_restarts").map(s).unwrap_or_default()
                );
                for pr in p.get("procs").and_then(Value::as_array).into_iter().flatten() {
                    println!("process   {} {}", s(&pr["pid"]), s(&pr["exe"]));
                }
            }
            println!("waited    {} ms", s(&r["elapsed_ms"]));
        }
        "session.reserve" => println!("{}", s(&r["id"])),
        "session.start" | "session.stop" | "session.wait" | "session.inspect" => session(r),
        "access.prepare" => println!(
            "access    {}{}{}, journal over {}, boot {}, {} ms",
            s(&r["method"]),
            if r["started_sshd"] == Value::Bool(true) {
                " (started the guest's sshd)"
            } else {
                " (already working)"
            },
            if r["configured_nic"] == Value::Bool(true) {
                ", configured the guest's network"
            } else {
                ""
            },
            s(&r["journal"]),
            s(&r["boot_id"]),
            s(&r["elapsed_ms"])
        ),
        "access.probe" => {
            println!(
                "ssh       {}",
                if r["ssh"]["accepted"] == Value::Bool(true) {
                    format!("accepted, boot {}", s(&r["ssh"]["boot_id"]))
                } else {
                    format!("not accepted ({})", s(&r["ssh"]["reason"]))
                }
            );
            println!(
                "serial    {}",
                if r["serial"]["connectable"] == Value::Bool(true) {
                    "connectable"
                } else {
                    "not connectable"
                }
            );
        }
        "guest.exec" => {}
        "session.health" => {
            for o in r["observations"].as_array().into_iter().flatten() {
                println!(
                    "{:<18} {:<12} {:<15} {}",
                    s(&o["name"]),
                    s(&o["status"]),
                    s(&o["source"]),
                    o["age_ms"].as_u64().map(|a| format!("{a} ms ago")).unwrap_or_default()
                );
            }
            // On Engine, app_process and engine_process give the same reasons.
            let mut said: Vec<&Value> = Vec::new();
            for p in r["observations"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|o| o["detail"]["problems"].as_array())
                .flatten()
            {
                if !said.contains(&p) {
                    println!("problem   {}", s(p));
                    said.push(p);
                }
            }
            for o in r["observations"].as_array().into_iter().flatten() {
                if let Some(why) = o["detail"]["message"].as_str().or(o["detail"]["reason"].as_str())
                    && o["status"] != "ok"
                {
                    println!("{:<18} {why}", s(&o["name"]));
                }
            }
            for u in r["unmet"].as_array().into_iter().flatten() {
                println!("unmet     {}", s(u));
            }
        }
        "session.screenshot" => println!(
            "{} {}x{} via {}, {:.0}% non-black",
            s(&r["path"]),
            s(&r["width"]),
            s(&r["height"]),
            s(&r["method"]),
            r["stats"]["nonblack_fraction"].as_f64().unwrap_or(0.0) * 100.0
        ),
        "session.collect" => {
            println!("out       {}", s(&r["out"]));
            for i in r["items"].as_array().into_iter().flatten() {
                println!("{:<9} {}", s(&i["status"]), s(&i["name"]));
            }
            for m in r["missing"].as_array().into_iter().flatten() {
                println!("missing   {} ({})", s(&m["name"]), s(&m["reason"]));
            }
            println!("quit events {}", s(&r["quit_events"]));
            println!(
                "build     {}, guest manifest {}",
                r["build_id"].as_str().unwrap_or("unknown"),
                r["guest_manifest"].as_str().unwrap_or("not checked")
            );
        }
        "session.list" => {
            for x in r["sessions"].as_array().into_iter().flatten() {
                println!(
                    "{}  {:<20} {:<9} {:<5} {}",
                    s(&x["id"]),
                    s(&x["instance"]),
                    s(&x["observed"]["effective_state"]),
                    s(&x["summary"]["arch"]),
                    s(&x["created_at"])
                );
            }
        }
        "session.prune" => println!(
            "lost {}, removed {}, expired reservations {}, copies left behind {}",
            r["lost"], r["removed"], r["expired_reservations"], r["removed_copies"]
        ),
        "layer.list" => {
            for l in r["layers"].as_array().into_iter().flatten() {
                println!(
                    "{:<24} {:<20} {:>10}  {}",
                    s(&l["instance"]),
                    s(&l["name"]),
                    size(&l["size_bytes"]),
                    entry_state(l)
                );
            }
        }
        "snapshot.list" => {
            for l in r["snapshots"].as_array().into_iter().flatten() {
                println!(
                    "{:<24} {:<20} {:>10}  {}  {}",
                    s(&l["instance"]),
                    s(&l["name"]),
                    size(&l["size_bytes"]),
                    s(&l["created_at"]),
                    entry_state(l)
                );
            }
        }
        "layer.inspect" | "snapshot.inspect" | "snapshot.create" => entry(r),
        "layer.drop_drive" => println!(
            "dropped   {} from layer {} of {}, {} freed; {} is as it was",
            s(&r["serial"]),
            s(&r["name"]),
            s(&r["instance"]),
            size(&r["freed_bytes"]),
            s(&r["path"])
        ),
        "layer.remove" | "snapshot.remove" => println!(
            "removed   {} of {}, {} freed",
            s(&r["name"]),
            s(&r["instance"]),
            size(&r["freed_bytes"])
        ),
        "session.supervise" | "build.supervise" => {}
        "build.start" => println!("{}", s(&r["id"])),
        "build.plan" => {
            println!("instance  {}", s(&r["instance"]));
            println!(
                "rootfs    {}",
                if r["rebuilds_rootfs"] == true {
                    "rebuilt"
                } else {
                    "kept"
                }
            );
            plan(r);
            let d = &r["dependents"];
            for n in ["layers", "snapshots"].iter().flat_map(|k| d[k].as_array()).flatten() {
                println!("depends   {}", s(n));
            }
        }
        "build.inspect" | "build.wait" | "build.cancel" => build(r),
        "build.list" => {
            for b in r["builds"].as_array().into_iter().flatten() {
                println!(
                    "{:<10} {:<10} {:<17} {:<24} {}",
                    s(&b["id"]),
                    s(&b["observed"]["effective_state"]),
                    s(&b["observed"]["phase"]),
                    s(&b["instance"]),
                    s(&b["created_at"])
                );
            }
        }
        "build.prune" => {
            for (label, key) in [("lost", "lost"), ("removed", "removed"), ("unmanaged", "unmanaged")] {
                for id in r[key].as_array().into_iter().flatten() {
                    println!("{label:<9} {}", s(id));
                }
            }
            for k in r["kept"].as_array().into_iter().flatten() {
                println!("kept      {} ({})", s(&k["id"]), s(&k["reason"]));
            }
        }
        _ => println!("{}", serde_json::to_string_pretty(r).unwrap()),
    }
}

/// The build's identity from its manifest, or why there is none.
fn build_info(b: &Value) {
    match b["status"].as_str() {
        Some("present") => {
            let m = &b["summary"];
            println!(
                "build     {} from QEngine {} at {}{}, {}",
                s(&m["build_id"]),
                s(&m["qengine_version"]),
                m["git_revision"]
                    .as_str()
                    .map(|r| r.chars().take(12).collect::<String>())
                    .unwrap_or_else(|| "unknown revision".into()),
                if m["git_dirty"] == true { "-dirty" } else { "" },
                s(&m["built_at"])
            );
            println!(
                "built for {} {} {}, image sha256 {}",
                s(&m["product_code"]),
                s(&m["architecture"]),
                m["release"].as_str().unwrap_or("release unknown"),
                m["image_sha256"]
                    .as_str()
                    .map(|d| d.chars().take(16).collect::<String>())
                    .unwrap_or_else(|| "unknown".into())
            );
        }
        Some("unknown") => println!("build     unknown: no build-info.json, built before build identity"),
        Some(st) => println!("build     {st}: {}", s(&b["error"])),
        None => {}
    }
}

/// A build plan, as `build --dry-run`, `build inspect` and `inspect` report it.
fn plan(p: &Value) {
    if p.is_null() {
        return;
    }
    let profile = p["profile"]["value"].as_str().unwrap_or("none");
    println!("profile   {profile} ({})", s(&p["profile"]["source"]));
    let m = &p["montero"];
    let o = &m["override"];
    println!(
        "montero   {} ({}{}){}",
        if m["effective"] == true { "on" } else { "off" },
        s(&m["source"]),
        o["value"]
            .as_str()
            .map(|v| format!(", override {v} from {}", s(&o["source"])))
            .unwrap_or_default(),
        m["unavailable"]
            .as_str()
            .map(|u| format!("; unavailable: {u}"))
            .unwrap_or_default()
    );
    let t = &p["target"];
    if !t["qt"].is_null() || !t["engine_release"].is_null() {
        println!("target    Qt {}, Engine {}", s(&t["qt"]), s(&t["engine_release"]));
    }
    let mods: Vec<String> = p["mods"]["installed"].as_array().into_iter().flatten().map(s).collect();
    if m["effective"] == true {
        println!(
            "mods      {} in {}{}",
            if mods.is_empty() {
                "none".into()
            } else {
                mods.join(", ")
            },
            s(&p["mods"]["directory"]),
            if p["mods"]["only"] == true { ", alone" } else { "" }
        );
    }
    if let Some(ov) = p["overlay"].as_object() {
        println!("overlay   {} {}", s(&ov["path"]), s(&ov["digest"]));
    }
    if p["preload_owner"] == "launcher" {
        println!("preload   left to the firmware's launcher");
    }
    if let Some(on) = p["internal_drive"].as_bool() {
        println!("drive     {}", if on { "internal" } else { "no internal" });
    }
    for f in p["features"].as_array().into_iter().flatten() {
        if f["requested"] == true {
            println!(
                "feature   {} {}{}",
                s(&f["feature"]),
                s(&f["state"]),
                f["reason"].as_str().map(|r| format!(": {r}")).unwrap_or_default()
            );
        }
    }
    for w in p["warnings"].as_array().into_iter().flatten() {
        println!("warning   {}", s(w));
    }
}

fn pushed(r: &Value) {
    println!("instance  {} {}", s(&r["instance"]), s(&r["action"]));
    println!("directory {}", s(&r["directory"]));
    for f in r["files"].as_array().into_iter().flatten() {
        println!(
            "{:<11} {:<9} {:>10}{}",
            s(&f["role"]),
            s(&f["action"]),
            size(&f["data_bytes"]),
            if f["changed_on_host"] == true {
                ", had changed on the host"
            } else {
                ""
            }
        );
    }
    println!(
        "sent      {} in {:.1} s",
        size(&r["sent_bytes"]),
        r["elapsed_ms"].as_f64().unwrap_or(0.0) / 1000.0
    );
    for w in r["warnings"].as_array().into_iter().flatten() {
        println!("warning   {}", s(w));
    }
}

fn host_probe(r: &Value) {
    let (os, cpu, mem) = (&r["os"], &r["cpu"], &r["memory"]);
    println!(
        "host      {}, {} {} on {}",
        s(&r["hostname"]),
        os["name"].as_str().unwrap_or(""),
        s(&os["release"]),
        s(&r["machine"])
    );
    let rev = &r["runtime"]["git_revision"];
    println!(
        "qengine   {} (API {}), revision {}{}",
        s(&r["qengine_version"]),
        s(&r["api_version"]),
        rev.as_str().map_or("unknown", |r| r.get(..12).unwrap_or(r)),
        if r["runtime"]["git_dirty"] == true {
            "-dirty"
        } else {
            ""
        }
    );
    let i = &r["install"];
    if i.is_object() {
        println!("installed {} in {}", s(&i["installed_at"]), s(&i["root"]));
        if i["state"] != "complete" || i["binary_matches"] != true {
            println!("warning   the installation is not whole; run scripts/remote/setup_host.sh again");
        }
    }
    let atomics = cpu["features"].as_array().map(|f| f.iter().any(|f| f == "atomics"));
    println!(
        "cpu       {} x {}{}",
        s(&cpu["count"]),
        s(&cpu["model"]),
        match atomics {
            Some(true) => ", LSE atomics",
            Some(false) => ", no LSE atomics",
            None => "",
        }
    );
    println!(
        "memory    {}, {} available, {} swap",
        size(&mem["total_bytes"]),
        size(&mem["available_bytes"]),
        size(&mem["swap_bytes"])
    );
    if let Some(d) = r["disk"].as_object() {
        println!(
            "disk      {} free of {} in {}",
            size(&d["free_bytes"]),
            size(&d["total_bytes"]),
            s(&d["path"])
        );
    }
    println!(
        "kvm       {}",
        match (&r["kvm"]["present"], &r["kvm"]["accessible"]) {
            (_, Value::Bool(true)) => "usable",
            (Value::Bool(true), _) => "present, not accessible to you",
            _ => "none",
        }
    );
    for tool in ["dumpe2fs", "qemu_img"] {
        if r[tool] == false {
            println!("missing   {}", tool.replace('_', "-"));
        }
    }
    if r["kill_user_processes"] == true {
        println!("warning   logind ends your sessions when you log out, KillUserProcesses=yes");
    }
    for g in r["guests"].as_array().into_iter().flatten() {
        // The other system's accelerator is in the JSON alone.
        if g["accel"] == if os["sysname"] == "Darwin" { "kvm" } else { "hvf" } {
            continue;
        }
        let what = format!("{:<6} {:<4}", s(&g["arch"]), s(&g["accel"]));
        if g["starts"] != true {
            println!("guest     {what} no, {}", s(&g["reason"]));
            continue;
        }
        println!(
            "guest     {what} starts, QEMU {} -cpu {}, application {}{}",
            s(&g["qemu_version"]),
            s(&g["cpu"]),
            s(&g["application"]),
            g["application_reason"]
                .as_str()
                .map(|w| format!(": {w}"))
                .unwrap_or_default()
        );
    }
}

fn uninstrumented(u: &Value) {
    for c in u["checks"].as_array().into_iter().flatten() {
        println!(
            "clean     {}{}",
            s(&c["what"]),
            c["reason"].as_str().map(|w| format!(": {w}")).unwrap_or_default()
        );
        for p in c["preloaded"].as_array().into_iter().flatten() {
            let libraries: Vec<String> = p["libraries"].as_array().into_iter().flatten().map(s).collect();
            println!("preloads  {} in {}", libraries.join(":"), s(&p["file"]));
        }
    }
}

fn instance(r: &Value) {
    let l = &r["launch"];
    println!("instance  {} ({})", s(&r["name"]), s(&r["state"]));
    let p = &r["product"];
    let code = p["code"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| format!("{} by default", s(&p["builder_default"])));
    println!(
        "device    {} on {}, product {}",
        s(&l["device"]["value"]),
        s(&l["arch"]["value"]),
        code
    );
    let fw = &r["firmware"];
    println!(
        "firmware  {}{}",
        s(&fw["recorded"]),
        if fw["exists"] == Value::Bool(true) {
            ""
        } else {
            " (not found here)"
        }
    );
    let q = &l["qemu"];
    println!(
        "qemu      {} -accel {} -cpu {} -m {} -smp {}",
        q["binary"]["value"].as_str().unwrap_or("not found"),
        sourced(&q["accel"]),
        s(&q["cpu"]["value"]),
        sourced(&q["mem"]),
        sourced(&q["smp"])
    );
    let d = &l["display"];
    println!(
        "display   {} from {}, {}, {} output{}",
        s(&d["mode"]),
        sourced(&d["requested"]),
        s(&d["screen"]["value"]),
        s(&d["outputs"]["value"]),
        if d["outputs"]["value"] == 1 { "" } else { "s" }
    );
    for c in d["changes"].as_array().into_iter().flatten() {
        println!("          {} -> {}: {}", s(&c["from"]), s(&c["to"]), s(&c["reason"]));
    }
    for disk in l["disks"]
        .as_array()
        .into_iter()
        .flatten()
        .chain([&l["kernel"], &l["initrd"]])
    {
        println!(
            "{:<9} {}{}",
            s(&disk["role"]),
            s(&disk["path"]["value"]),
            if disk["exists"] == Value::Bool(true) {
                ""
            } else {
                " (missing)"
            }
        );
    }
    for d in l["drives"].as_array().into_iter().flatten() {
        println!(
            "drive     {}, serial {}{}",
            s(&d["path"]),
            s(&d["serial"]),
            if d["read_only"] == true { ", read-only" } else { "" }
        );
    }
    for o in l["overlays"].as_array().into_iter().flatten() {
        println!("overlay   {} from {}", s(&o["role"]), s(&o["path"]));
    }
    if let Some(tag) = l["loadvm"].as_str() {
        println!("resumes   {tag}");
    }
    println!("root      UUID={}", s(&l["root_uuid"]));
    for li in l["listeners"].as_array().into_iter().flatten() {
        let addr = match li["address"].as_str() {
            Some("") => "*".to_string(),
            Some(a) => a.to_string(),
            None => "-".into(),
        };
        let at = li["port"].as_u64().map(|p| format!("{addr}:{p}")).unwrap_or(addr);
        println!(
            "listen    {:<11} {at}{}",
            s(&li["kind"]),
            if li["loopback"] == Value::Bool(true) {
                ""
            } else {
                " (all interfaces)"
            }
        );
    }
    println!("network   {}", s(&l["network"]["mode"]));
    host_services(&l["network"]);
    plan(&r["build"]["plan"]);
    build_info(&r["build"]["build_info"]);
    let a = &l["audio"];
    println!(
        "audio     {} via {}",
        a["card"].as_str().unwrap_or("none"),
        s(&a["backend"]["value"])
    );
    let sup = &r["snapshot_support"];
    println!("layers    {}", s(&sup["layers"]));
    println!("snapshots {}", s(&sup["snapshots"]));
    for n in ["reasons", "notes"].iter().flat_map(|k| sup[k].as_array()).flatten() {
        println!("          {}", s(&n["message"]));
    }
    for o in l["overrides"].as_array().into_iter().flatten() {
        println!(
            "override  {}={} from the {}",
            s(&o["key"]),
            s(&o["value"]),
            s(&o["source"])
        );
    }
    for k in l["ignored"].as_array().into_iter().flatten() {
        if k["reason"] != "build_record" {
            println!("ignored   {} ({})", s(&k["key"]), s(&k["reason"]).replace('_', " "));
        }
    }
    notes("warning", &r["warnings"]);
    notes("warning", &l["warnings"]);
    notes("problem", &r["problems"]);
    notes("problem", &l["problems"]);
}

fn host_services(network: &Value) {
    for h in network["host_services"].as_array().into_iter().flatten() {
        println!(
            "service   {} in the guest is {}:{}{}",
            s(&h["guest"]),
            s(&h["host_address"]),
            s(&h["host_port"]),
            if h["listening_at_start"] == false {
                ", where nothing listened at the start"
            } else {
                ""
            }
        );
    }
}

fn writes(drive: &Value) -> &'static str {
    match drive["writes"].as_str() {
        Some("file") => ", writes go to the image",
        Some("layer") => ", writes stay in the layer",
        Some("copy") => ", writes go with the session",
        Some("dropped") => ", writes are dropped",
        _ => ", read-only",
    }
}

fn session(r: &Value) {
    println!("session   {} ({})", s(&r["id"]), s(&r["observed"]["effective_state"]));
    let m = &r["summary"];
    println!(
        "instance  {}: {} {} {}, firmware {}",
        s(&r["instance"]),
        s(&m["device"]),
        s(&m["arch"]),
        s(&m["product"]),
        s(&m["firmware"])
    );
    println!(
        "accel     {} planned, {} reported",
        s(&m["accel_planned"]),
        r["accel_actual"].as_str().unwrap_or("not yet")
    );
    let d = &r["disks"];
    if let Some(layer) = d["layer"].as_str() {
        let made = if d["layer_created"] == true { ", made by it" } else { "" };
        println!("layer     {layer}{made}");
    }
    for d in r["drives"].as_array().into_iter().flatten() {
        println!("drive     {} is {}{}", s(&d["path"]), s(&d["guest_path"]), writes(d));
        for f in d["filesystems"].as_array().into_iter().flatten() {
            println!(
                "          {}{} {}, {}",
                f["partition"]
                    .as_u64()
                    .map_or(String::new(), |n| format!("partition {n}: ")),
                f["filesystem"].as_str().unwrap_or("no known filesystem"),
                f["label"]
                    .as_str()
                    .map_or("without a label".into(), |l| format!("\"{l}\"")),
                size(&f["size_bytes"])
            );
        }
    }
    notes("warning", &r["drive_warnings"]);
    let network = &r["network"];
    if network["mode"] == "isolated" {
        let from = if network["inherited"] == true {
            ", as before"
        } else {
            ""
        };
        println!("network   isolated{from}");
    }
    host_services(network);
    if let Some(v) = r["restore"].as_object() {
        println!(
            "restored  from {} of session {}, {}",
            v.get("snapshot").map(s).unwrap_or_default(),
            v.get("origin_session").map(s).unwrap_or_default(),
            v.get("phase").map(s).unwrap_or_default()
        );
        for a in v.get("attempts").and_then(Value::as_array).into_iter().flatten() {
            println!(
                "attempt   {} {}{}",
                s(&a["number"]),
                s(&a["result"]),
                a["reason"]["message"]
                    .as_str()
                    .map(|m| format!(", {}: {m}", s(&a["reason"]["code"])))
                    .unwrap_or_default()
            );
        }
    }
    if let Some(o) = r["operation"].as_object() {
        println!(
            "snapshot  {} is being made, {}",
            o.get("name").map(s).unwrap_or_default(),
            o.get("phase").map(s).unwrap_or_default()
        );
    }
    if let Some(l) = r["lease"].as_object() {
        println!(
            "lease     {} s, until {}",
            l.get("seconds").map(s).unwrap_or_default(),
            l.get("expires_at").map(s).unwrap_or_default()
        );
    }
    if let Some(a) = r["access"].as_object() {
        println!(
            "access    {}, boot {}",
            a.get("method").map(s).unwrap_or_default(),
            a.get("boot_id").map(s).unwrap_or_default()
        );
    }
    let e = &r["endpoints"];
    for k in ["ssh", "vnc", "engine_vnc", "qmp", "serial"] {
        if !e[k].is_null() {
            println!("{k:<9} {}", s(&e[k]));
        }
    }
    if let Some(q) = r["observed"]["qmp"].as_object() {
        println!(
            "qmp now   {}",
            q.get("status").map(s).unwrap_or_else(|| "unreachable".into())
        );
    }
    if let Some(x) = r["exit"].as_object() {
        println!(
            "exit      code {} signal {} at {}",
            x.get("code").map(s).unwrap_or_default(),
            x.get("signal").map(s).unwrap_or_default(),
            x.get("at").map(s).unwrap_or_default()
        );
    }
    if let Some(f) = r["failure"].as_object() {
        println!(
            "failure   {}: {}",
            f.get("code").map(s).unwrap_or_default(),
            f.get("message").map(s).unwrap_or_default()
        );
    }
    if let Some(st) = r["stop"].as_object() {
        let steps: Vec<String> = st
            .get("steps")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(s)
            .collect();
        println!(
            "stopped   {} in {} ms",
            steps.join(", "),
            st.get("elapsed_ms").map(s).unwrap_or_default()
        );
    }
}

fn build(r: &Value) {
    let o = &r["observed"];
    println!(
        "build     {} {} (phase {})",
        s(&r["id"]),
        s(&o["effective_state"]),
        s(&o["phase"])
    );
    println!("instance  {}", s(&r["instance"]));
    println!("firmware  {}", s(&r["request"]["firmware"]));
    println!("started   {}", s(&r["created_at"]));
    println!("log       {}", s(&r["paths"]["log"]));
    plan(&o["plan"]);
    if let Some(f) = r["failure"].as_object() {
        println!("failure   {}: {}", s(&f["code"]), s(&f["message"]));
    }
    let c = &r["cleanup"];
    if !c.is_null() {
        let count = |k: &str| c[k].as_array().map(|a| a.len()).unwrap_or(0);
        println!(
            "cleanup   {}: {} containers removed, {} left; {} loop devices detached, {} left",
            if c["ok"] == true { "nothing left" } else { "INCOMPLETE" },
            count("containers_removed"),
            count("containers_left"),
            count("loops_detached"),
            count("loops_left")
        );
    }
    let res = &o["resources"];
    for c in res["containers"].as_array().into_iter().flatten() {
        println!(
            "container {} {}",
            s(&c["name"]),
            if c["released"] == true {
                "exited"
            } else {
                "not recorded as exited"
            }
        );
    }
    for l in res["loops"].as_array().into_iter().flatten() {
        println!(
            "loop      {} {} {}",
            s(&l["device"]),
            s(&l["backing"]),
            if l["released"] == true {
                "released"
            } else {
                "not recorded as released"
            }
        );
    }
}
