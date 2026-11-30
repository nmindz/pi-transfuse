//! `memories` end to end: two in-process fake Hindsight servers stand for two
//! hosts, speaking the document list, transfer export/import and operation
//! endpoints the command uses.

use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_pi-transfuse");

/// Documents by id, in insertion order.
type Bank = Arc<Mutex<Vec<Value>>>;

fn serve(bank: Bank) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let exports: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            handle(stream, &bank, &exports);
        }
    });
    url
}

fn handle(mut stream: TcpStream, bank: &Bank, exports: &Arc<Mutex<Vec<Vec<u8>>>>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let mut parts = line.split_whitespace();
    let (method, target) = (
        parts.next().unwrap_or("").to_string(),
        parts.next().unwrap_or("").to_string(),
    );
    let mut length = 0;
    let mut boundary = String::new();
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).unwrap();
        if header.trim().is_empty() {
            break;
        }
        let lower = header.to_lowercase();
        if let Some(v) = lower.strip_prefix("content-length:") {
            length = v.trim().parse().unwrap();
        }
        if let Some(i) = header.find("boundary=") {
            boundary = header[i + 9..].trim().to_string();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let params: Vec<(&str, &str)> = query.split('&').filter_map(|p| p.split_once('=')).collect();
    let (status, content): (u16, Vec<u8>) = match (method.as_str(), path) {
        ("GET", "/health") => (200, b"{}".to_vec()),
        ("GET", "/v1/default/banks/omp/documents") => {
            let docs = bank.lock().unwrap();
            let items: Vec<Value> = docs
                .iter()
                .map(|d| json!({"id": d["id"], "content_hash": d["hash"], "tags": d["tags"], "memory_unit_count": d["facts"].as_array().map_or(0, Vec::len), "created_at": d["created_at"]}))
                .collect();
            (
                200,
                json!({"items": items, "total": docs.len()})
                    .to_string()
                    .into_bytes(),
            )
        }
        ("POST", "/v1/default/banks/omp/document-transfer/export") => {
            let ids: Vec<&str> = params
                .iter()
                .filter(|(k, _)| *k == "document_id")
                .map(|(_, v)| *v)
                .collect();
            let docs = bank.lock().unwrap();
            let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
            let o = zip::write::SimpleFileOptions::default();
            zip.start_file("manifest.json", o).unwrap();
            zip.write_all(b"{\"schema_version\":1}").unwrap();
            for (n, doc) in docs
                .iter()
                .filter(|d| ids.contains(&d["id"].as_str().unwrap()))
                .enumerate()
            {
                zip.start_file(format!("documents/{n:06}.json"), o).unwrap();
                zip.write_all(doc.to_string().as_bytes()).unwrap();
            }
            let mut store = exports.lock().unwrap();
            store.push(zip.finish().unwrap().into_inner());
            (
                200,
                json!({"operation_id": format!("export-{}", store.len() - 1)})
                    .to_string()
                    .into_bytes(),
            )
        }
        ("POST", "/v1/default/banks/omp/document-transfer") => {
            let start = body.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
            let end = body.len() - format!("\r\n--{boundary}--\r\n").len();
            let mut zip = zip::ZipArchive::new(Cursor::new(&body[start..end])).unwrap();
            let mut docs = bank.lock().unwrap();
            let mut imported = 0;
            for i in 0..zip.len() {
                let mut entry = zip.by_index(i).unwrap();
                if !entry.name().unwrap().starts_with("documents/") {
                    continue;
                }
                let mut text = String::new();
                entry.read_to_string(&mut text).unwrap();
                let doc: Value = serde_json::from_str(&text).unwrap();
                if !docs.iter().any(|d| d["id"] == doc["id"]) {
                    docs.push(doc);
                    imported += 1;
                }
            }
            (
                200,
                json!({"operation_id": format!("import-{imported}")})
                    .to_string()
                    .into_bytes(),
            )
        }
        ("GET", p) if p.starts_with("/v1/default/banks/omp/operations/") => {
            let id = p.rsplit('/').next().unwrap();
            let meta = match id.split_once('-') {
                Some(("export", n)) => {
                    json!({"download_url": format!("/v1/default/files/download/{n}")})
                }
                Some((_, n)) => json!({"imported": n.parse::<u64>().unwrap()}),
                None => json!({}),
            };
            (
                200,
                json!({"status": "completed", "result_metadata": meta})
                    .to_string()
                    .into_bytes(),
            )
        }
        ("GET", p) if p.starts_with("/v1/default/files/download/") => {
            let n: usize = p.rsplit('/').next().unwrap().parse().unwrap();
            (200, exports.lock().unwrap()[n].clone())
        }
        _ => (404, b"{}".to_vec()),
    };
    let head = format!(
        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        content.len()
    );
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(&content).unwrap();
}

fn doc(id: &str, tag: &str, at: &str) -> Value {
    json!({"id": id, "hash": format!("h-{id}"), "tags": [tag], "created_at": at, "facts": [{"text": id, "tags": [tag]}]})
}

fn run(args: &[&str]) -> String {
    let home = std::env::temp_dir().join(format!("pi-transfuse-memories-{}", std::process::id()));
    let out = Command::new(BIN)
        .args(["memories"])
        .args(args)
        .env("OMP_HOME", home)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

fn tags(bank: &Bank, id: &str) -> (Value, Value) {
    let docs = bank.lock().unwrap();
    let d = docs.iter().find(|d| d["id"] == id).unwrap();
    (d["tags"].clone(), d["facts"][0]["tags"].clone())
}

#[test]
fn copy_remaps_projects_and_reruns_copy_nothing() {
    let a: Bank = Arc::new(Mutex::new(vec![
        doc("d1", "project:hyperfps", "1"),
        doc("d2", "project:hyperfps", "2"),
        doc("d3", "project:other", "3"),
    ]));
    let b: Bank = Arc::default();
    let (ua, ub) = (serve(a.clone()), serve(b.clone()));

    let dry = run(&[
        "copy",
        "--from",
        &ua,
        "--to",
        &ub,
        "-p",
        "~/Projects/_myself/hyperfps=~/Projects/hfps",
        "--dry-run",
    ]);
    assert!(dry.contains("2 document(s) to copy"), "{dry}");
    assert!(dry.contains("project:hyperfps -> project:hfps"), "{dry}");
    assert!(b.lock().unwrap().is_empty());

    run(&[
        "copy",
        "--from",
        &ua,
        "--to",
        &ub,
        "-p",
        "~/Projects/_myself/hyperfps=~/Projects/hfps",
        "--limit",
        "1",
    ]);
    assert_eq!(b.lock().unwrap().len(), 1);
    assert_eq!(
        tags(&b, "d1"),
        (json!(["project:hfps"]), json!(["project:hfps"]))
    );

    run(&[
        "copy",
        "--from",
        &ua,
        "--to",
        &ub,
        "-p",
        "~/Projects/_myself/hyperfps=~/Projects/hfps",
    ]);
    let again = run(&[
        "copy",
        "--from",
        &ua,
        "--to",
        &ub,
        "-p",
        "~/Projects/_myself/hyperfps=~/Projects/hfps",
    ]);
    assert!(
        again.contains("0 document(s) to copy, 2 already there"),
        "{again}"
    );
    assert_eq!(b.lock().unwrap().len(), 2);
    // The source is untouched.
    assert_eq!(tags(&a, "d1").0, json!(["project:hyperfps"]));
}

#[test]
fn sync_gives_both_sides_the_union() {
    let a: Bank = Arc::new(Mutex::new(vec![doc("a1", "project:app", "1")]));
    let b: Bank = Arc::new(Mutex::new(vec![
        doc("b1", "project:web", "2"),
        doc("b2", "project:else", "3"),
    ]));
    let (ua, ub) = (serve(a.clone()), serve(b.clone()));

    run(&["sync", &ua, &ub, "-p", "/x/app=/y/web"]);
    let ids = |bank: &Bank| {
        let mut v: Vec<String> = bank
            .lock()
            .unwrap()
            .iter()
            .map(|d| d["id"].as_str().unwrap().to_string())
            .collect();
        v.sort();
        v
    };
    assert_eq!(ids(&a), ["a1", "b1"]);
    assert_eq!(ids(&b), ["a1", "b1", "b2"]);
    assert_eq!(tags(&a, "b1").0, json!(["project:app"]));
    assert_eq!(tags(&b, "a1").0, json!(["project:web"]));

    let again = run(&["sync", &ua, &ub, "-p", "/x/app=/y/web"]);
    assert_eq!(again.matches("0 document(s) to copy").count(), 2, "{again}");
}

#[test]
fn this_host_by_name_needs_no_ssh() {
    let a: Bank = Arc::new(Mutex::new(vec![doc("s1", "project:app", "1")]));
    let ua = serve(a.clone());
    let home = std::env::temp_dir().join(format!("pi-transfuse-memories-self-{}", std::process::id()));
    std::fs::create_dir_all(home.join("agent")).unwrap();
    std::fs::write(home.join("agent/config.yml"), format!("hindsight:\n  apiUrl: {ua}\n")).unwrap();
    let host = String::from_utf8(Command::new("hostname").output().unwrap().stdout).unwrap().trim().to_string();
    for server in ["localhost", host.as_str()] {
        // ssh that cannot run: a tunnel attempt would fail the command.
        let out = Command::new(BIN)
            .args(["memories", "list", server, "--ssh", "/nonexistent/ssh"])
            .env("OMP_HOME", &home)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{server}: {stdout}{}", String::from_utf8_lossy(&out.stderr));
        assert!(stdout.contains("(local) bank omp") && stdout.contains("project:app"), "{stdout}");
    }
}
