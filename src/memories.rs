//! `memories`: copies OMP's Hindsight memories between two Hindsight servers,
//! one way (`copy`) or both ways (`sync`), project by project.
//!
//! OMP with `hindsight.scoping: per-project-tagged` keeps every project in one
//! bank (`omp` unless `hindsight.bankId` says otherwise) and tags what it
//! retains `project:<basename of the project root, lowercased>`. A Hindsight
//! memory comes from a document (the retained text, its chunks and extracted
//! facts), so documents are what travel: the source exports them as a transfer
//! archive, project tags are rewritten for the destination path, and the
//! destination imports the archive. Import re-embeds the facts and resolves
//! entities without running the LLM, and consolidation derives observations
//! there again. Documents the destination already holds, by id or by content
//! hash, are skipped, so a rerun copies nothing new.
//!
//! A server is `local` (this host's `hindsight.apiUrl`), an `http(s)://` URL,
//! or an ssh destination, reached through an `ssh -L` tunnel to the same port
//! on that host's loopback (or `--remote-url`).

use std::collections::{BTreeMap, HashSet};
use std::io::{Cursor, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use clap::{Args, Subcommand};
use serde::Deserialize;
use serde_json::Value;

const TAG_PREFIX: &str = "project:";
const DEFAULT_URL: &str = "http://localhost:8888";
const DEFAULT_BANK: &str = "omp";
const PAGE: usize = 500;
/// Documents per transfer archive.
const BATCH: usize = 25;

#[derive(Debug, Subcommand)]
pub enum Command {
    /// List the projects a Hindsight server holds memories for.
    List(ListArgs),
    /// Copy memories from one Hindsight server to another.
    Copy(CopyArgs),
    /// Copy memories both ways, so both servers end up with the union.
    Sync(SyncArgs),
}

#[derive(Debug, Args)]
pub struct Common {
    /// Hindsight bank; `hindsight.bankId` from OMP's config, else `omp`.
    #[arg(long)]
    pub bank: Option<String>,
    /// Hindsight API on an ssh host, as seen from that host; this host's
    /// `hindsight.apiUrl` when omitted.
    #[arg(long, value_name = "URL")]
    pub remote_url: Option<String>,
    /// ssh client used for tunnels.
    #[arg(long, value_name = "PROGRAM", default_value = "ssh")]
    pub ssh: PathBuf,
    /// Extra argument for ssh, before the host; repeat for more.
    #[arg(long, value_name = "ARG", allow_hyphen_values = true)]
    pub ssh_arg: Vec<String>,
}

#[derive(Debug, Args)]
pub struct ListArgs {
    /// `local`, an `http(s)://` URL, or an ssh destination.
    #[arg(default_value = "local")]
    pub server: String,
    #[command(flatten)]
    pub common: Common,
}

#[derive(Debug, Args)]
pub struct Selection {
    /// Project to copy, as a path (`~/Projects/app`) or a tag (`project:app`);
    /// `SRC=DST` puts it under another project on the destination. Repeat for more.
    #[arg(short, long, value_name = "SRC[=DST]")]
    pub project: Vec<String>,
    /// Copy every document, project-tagged or not; `--project` still remaps.
    #[arg(long)]
    pub all: bool,
    /// Copy at most this many documents each way, oldest first.
    #[arg(long, value_name = "N")]
    pub limit: Option<usize>,
    /// Print what would be copied without importing anything.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Args)]
pub struct CopyArgs {
    /// Server to copy from: `local`, an `http(s)://` URL, or an ssh destination.
    #[arg(long)]
    pub from: String,
    /// Server to copy to.
    #[arg(long)]
    pub to: String,
    #[command(flatten)]
    pub selection: Selection,
    #[command(flatten)]
    pub common: Common,
}

#[derive(Debug, Args)]
pub struct SyncArgs {
    /// First server; `--project` paths on the left of `=` are its own.
    pub a: String,
    /// Second server; `--project` paths on the right of `=` are its own.
    pub b: String,
    #[command(flatten)]
    pub selection: Selection,
    #[command(flatten)]
    pub common: Common,
}

pub fn run(command: Command) -> Result<i32> {
    match command {
        Command::List(args) => {
            let config = Config::load(&args.common);
            let server = Server::open(&args.server, &config, &args.common)?;
            let mut counts: BTreeMap<String, usize> = BTreeMap::new();
            for doc in server.documents()? {
                let key = doc
                    .tags
                    .iter()
                    .find(|t| t.starts_with(TAG_PREFIX))
                    .cloned()
                    .unwrap_or_else(|| "(untagged)".into());
                *counts.entry(key).or_default() += 1;
            }
            println!("{} bank {}", server.label, server.bank);
            for (tag, count) in counts {
                println!("{count:>6}  {tag}");
            }
            Ok(0)
        }
        Command::Copy(args) => {
            let config = Config::load(&args.common);
            let map = Mapping::parse(&args.selection)?;
            let from = Server::open(&args.from, &config, &args.common)?;
            let to = Server::open(&args.to, &config, &args.common)?;
            let plan = Plan::build(&from, &to, &map)?;
            let report = plan.execute(&from, &to, &map, args.selection.dry_run)?;
            Ok(report.exit_code())
        }
        Command::Sync(args) => {
            let config = Config::load(&args.common);
            let forward = Mapping::parse(&args.selection)?;
            let backward = forward.inverse();
            let a = Server::open(&args.a, &config, &args.common)?;
            let b = Server::open(&args.b, &config, &args.common)?;
            // Both plans come from the state before either copy, so nothing
            // copied one way is planned to come back.
            let ab = Plan::build(&a, &b, &forward)?;
            let ba = Plan::build(&b, &a, &backward)?;
            let first = ab.execute(&a, &b, &forward, args.selection.dry_run)?;
            let second = ba.execute(&b, &a, &backward, args.selection.dry_run)?;
            Ok(first.exit_code().max(second.exit_code()))
        }
    }
}

/// OMP's Hindsight settings on this host.
struct Config {
    url: String,
    bank: String,
}

impl Config {
    fn load(common: &Common) -> Config {
        let text = std::fs::read_to_string(crate::paths::omp_home().join("agent/config.yml"))
            .unwrap_or_default();
        let (url, bank_id, prefix) = hindsight_settings(&text);
        let bank = common.bank.clone().unwrap_or_else(|| {
            let id = bank_id.unwrap_or_else(|| DEFAULT_BANK.into());
            match prefix {
                Some(prefix) => format!("{prefix}-{id}"),
                None => id,
            }
        });
        Config {
            url: url.unwrap_or_else(|| DEFAULT_URL.into()),
            bank,
        }
    }
}

/// `apiUrl`, `bankId` and `bankIdPrefix` under the top-level `hindsight:` key.
fn hindsight_settings(yaml: &str) -> (Option<String>, Option<String>, Option<String>) {
    let (mut url, mut bank, mut prefix) = (None, None, None);
    let mut inside = false;
    for line in yaml.lines() {
        if !line.starts_with([' ', '\t']) && !line.trim().is_empty() {
            inside = line.trim_end() == "hindsight:";
            continue;
        }
        if !inside {
            continue;
        }
        let Some((key, value)) = line.trim().split_once(':') else {
            continue;
        };
        let value = value.trim().trim_matches(['"', '\'']).to_string();
        match key.trim() {
            "apiUrl" if !value.is_empty() => url = Some(value),
            "bankId" if !value.is_empty() => bank = Some(value),
            "bankIdPrefix" if !value.is_empty() => prefix = Some(value),
            _ => {}
        }
    }
    (url, bank, prefix)
}

/// The tag OMP gives memories retained in `project`: a path's basename,
/// lowercased, or a tag as written.
pub fn project_tag(project: &str) -> Result<String> {
    if let Some(name) = project.strip_prefix(TAG_PREFIX) {
        if name.is_empty() {
            bail!("{project:?} names no project");
        }
        return Ok(project.to_string());
    }
    let name = Path::new(project.trim_end_matches('/'))
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_lowercase)
        .filter(|n| !n.is_empty())
        .ok_or_else(|| anyhow!("{project:?} is not a project path"))?;
    Ok(format!("{TAG_PREFIX}{name}"))
}

/// Which project tags travel, and what each becomes on the destination.
#[derive(Debug, Clone, PartialEq)]
pub struct Mapping {
    rename: BTreeMap<String, String>,
    all: bool,
    limit: Option<usize>,
}

impl Mapping {
    fn parse(selection: &Selection) -> Result<Mapping> {
        Ok(Mapping {
            limit: selection.limit,
            ..Mapping::new(&selection.project, selection.all)?
        })
    }

    pub fn new(projects: &[String], all: bool) -> Result<Mapping> {
        if projects.is_empty() && !all {
            bail!("name a --project, or pass --all");
        }
        let mut rename = BTreeMap::new();
        for spec in projects {
            let (src, dst) = spec.split_once('=').unwrap_or((spec, spec));
            let (src, dst) = (project_tag(src)?, project_tag(dst)?);
            if rename.insert(src.clone(), dst).is_some() {
                bail!("{src} is named twice");
            }
        }
        Ok(Mapping {
            rename,
            all,
            limit: None,
        })
    }

    fn inverse(&self) -> Mapping {
        Mapping {
            rename: self
                .rename
                .iter()
                .map(|(s, d)| (d.clone(), s.clone()))
                .collect(),
            all: self.all,
            limit: self.limit,
        }
    }

    fn selects(&self, tags: &[String]) -> bool {
        self.all || tags.iter().any(|t| self.rename.contains_key(t))
    }

    pub fn retag(&self, tags: &[String]) -> Vec<String> {
        let mut out: Vec<String> = Vec::with_capacity(tags.len());
        for tag in tags {
            let tag = self.rename.get(tag).unwrap_or(tag);
            if !out.contains(tag) {
                out.push(tag.clone());
            }
        }
        out
    }
}

#[derive(Debug, Clone, Deserialize)]
struct Document {
    id: String,
    #[serde(default)]
    content_hash: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    memory_unit_count: usize,
    #[serde(default)]
    created_at: String,
}

#[derive(Deserialize)]
struct DocumentPage {
    items: Vec<Document>,
    #[serde(default)]
    total: Option<usize>,
}

/// One Hindsight server, maybe behind an ssh tunnel that lives as long as it.
struct Server {
    label: String,
    base: String,
    bank: String,
    agent: ureq::Agent,
    tunnel: Option<Child>,
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(mut child) = self.tunnel.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Server {
    fn open(spec: &str, config: &Config, common: &Common) -> Result<Server> {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(600)))
            .build()
            .into();
        let (label, base, tunnel) = if spec == "local" {
            ("local".to_string(), config.url.clone(), None)
        } else if names_this_host(spec, common) {
            (format!("{spec} (local)"), config.url.clone(), None)
        } else if spec.starts_with("http://") || spec.starts_with("https://") {
            (spec.to_string(), spec.to_string(), None)
        } else {
            let remote = common
                .remote_url
                .clone()
                .unwrap_or_else(|| config.url.clone());
            let (host, port) = host_port(&remote)?;
            let local = free_port()?;
            let child = Process::new(&common.ssh)
                .args([
                    "-N",
                    "-T",
                    "-o",
                    "ExitOnForwardFailure=yes",
                    "-L",
                    &format!("127.0.0.1:{local}:{host}:{port}"),
                ])
                .args(&common.ssh_arg)
                .arg("--")
                .arg(spec)
                .stdin(Stdio::null())
                .spawn()
                .with_context(|| format!("run {}", common.ssh.display()))?;
            (
                spec.to_string(),
                format!("http://127.0.0.1:{local}"),
                Some(child),
            )
        };
        let mut server = Server {
            label,
            base: base.trim_end_matches('/').to_string(),
            bank: config.bank.clone(),
            agent,
            tunnel,
        };
        server.wait_ready()?;
        Ok(server)
    }

    fn wait_ready(&mut self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(child) = &mut self.tunnel {
                if let Some(status) = child.try_wait()? {
                    bail!("ssh tunnel to {} exited with {status}", self.label);
                }
            }
            match self.agent.get(&format!("{}/health", self.base)).call() {
                Ok(_) => return Ok(()),
                Err(err) if self.tunnel.is_none() || Instant::now() > deadline => {
                    return Err(anyhow!(err)).with_context(|| {
                        format!("reach Hindsight at {} ({})", self.label, self.base)
                    });
                }
                Err(_) => std::thread::sleep(Duration::from_millis(200)),
            }
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}/v1/default/banks/{}{path}", self.base, self.bank)
    }

    /// Every document in the bank.
    fn documents(&self) -> Result<Vec<Document>> {
        let mut out = Vec::new();
        loop {
            let page: DocumentPage = self
                .agent
                .get(&self.url("/documents"))
                .query("limit", PAGE.to_string())
                .query("offset", out.len().to_string())
                .call()
                .with_context(|| format!("list documents on {}", self.label))?
                .body_mut()
                .read_json()?;
            let done = page.items.len() < PAGE
                || page
                    .total
                    .is_some_and(|t| out.len() + page.items.len() >= t);
            out.extend(page.items);
            if done {
                return Ok(out);
            }
        }
    }

    /// A transfer archive holding `ids`.
    fn export(&self, ids: &[String]) -> Result<Vec<u8>> {
        let mut request = self.agent.post(&self.url("/document-transfer/export"));
        for id in ids {
            request = request.query("document_id", id);
        }
        let op: Value = request
            .send_empty()
            .with_context(|| format!("export from {}", self.label))?
            .body_mut()
            .read_json()?;
        let meta = self.finish(&op)?;
        let download = meta["download_url"]
            .as_str()
            .ok_or_else(|| anyhow!("export on {} gave no download_url", self.label))?;
        let mut body = self
            .agent
            .get(&format!("{}{download}", self.base))
            .call()?
            .into_body();
        Ok(body.with_config().limit(u64::MAX).read_to_vec()?)
    }

    /// Imports a transfer archive, keeping documents that already exist.
    fn import(&self, archive: &[u8]) -> Result<Value> {
        let boundary = format!(
            "pi-transfuse-{:x}",
            std::process::id() as u128 * 0x9e37_79b9 + archive.len() as u128
        );
        let body = multipart(&boundary, "file", "transfer.zip", archive);
        let op: Value = self
            .agent
            .post(&self.url("/document-transfer"))
            .query("on_conflict", "skip")
            .header(
                "Content-Type",
                &format!("multipart/form-data; boundary={boundary}"),
            )
            .send(&body[..])
            .with_context(|| format!("import into {}", self.label))?
            .body_mut()
            .read_json()?;
        self.finish(&op)
    }

    /// Waits for an async operation and returns its result metadata.
    fn finish(&self, op: &Value) -> Result<Value> {
        let id = op["operation_id"]
            .as_str()
            .ok_or_else(|| anyhow!("{} returned no operation_id: {op}", self.label))?;
        let deadline = Instant::now() + Duration::from_secs(1800);
        loop {
            let status: Value = self
                .agent
                .get(&self.url(&format!("/operations/{id}")))
                .call()?
                .body_mut()
                .read_json()?;
            match status["status"].as_str().unwrap_or("") {
                "completed" => return Ok(status["result_metadata"].clone()),
                "failed" | "cancelled" | "not_found" => {
                    bail!(
                        "operation {id} on {}: {} {}",
                        self.label,
                        status["status"],
                        status["error_message"]
                    )
                }
                _ if Instant::now() > deadline => {
                    bail!("operation {id} on {} did not finish", self.label)
                }
                _ => std::thread::sleep(Duration::from_millis(300)),
            }
        }
    }
}

/// True when an ssh destination is this host: its hostname, short name,
/// `localhost`, a loopback address, or this host's Tailscale name or address,
/// as written or as `ssh -G` resolves it. Such a server is reached directly,
/// since ssh to oneself often has no authorized key.
fn names_this_host(spec: &str, common: &Common) -> bool {
    let host = spec.rsplit_once('@').map_or(spec, |(_, h)| h);
    let mut candidates = vec![host.to_string()];
    if let Ok(out) = Process::new(&common.ssh).args(&common.ssh_arg).args(["-G", "--", spec]).stderr(Stdio::null()).output() {
        let text = String::from_utf8_lossy(&out.stdout);
        candidates.extend(text.lines().filter_map(|l| l.strip_prefix("hostname ")).map(str::to_string));
    }
    let names = own_names();
    candidates.iter().any(|c| is_own_name(c, &names))
}

/// Names and addresses this host answers to.
fn own_names() -> Vec<String> {
    let mut names: Vec<String> = ["localhost", "127.0.0.1", "::1"].map(String::from).to_vec();
    if let Some(name) = hostname() {
        let short = name.split('.').next().unwrap_or(&name).to_string();
        names.push(format!("{short}.local"));
        names.push(short);
        names.push(name);
    }
    for cli in ["tailscale", "/Applications/Tailscale.app/Contents/MacOS/Tailscale"] {
        let Ok(out) = Process::new(cli).args(["status", "--self", "--json"]).stderr(Stdio::null()).output() else { continue };
        let Ok(status) = serde_json::from_slice::<Value>(&out.stdout) else { continue };
        let me = &status["Self"];
        names.extend(me["DNSName"].as_str().map(str::to_string));
        names.extend(me["TailscaleIPs"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string));
        break;
    }
    names
}

fn hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for its length, and gethostname NUL-terminates within it on success.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8(buf[..end].to_vec()).ok().filter(|n| !n.is_empty())
}

/// Case-insensitive, ignoring a trailing dot and IPv6 brackets.
fn is_own_name(candidate: &str, names: &[String]) -> bool {
    let norm = |s: &str| s.trim_start_matches('[').trim_end_matches(']').trim_end_matches('.').to_ascii_lowercase();
    let c = norm(candidate);
    !c.is_empty() && names.iter().any(|n| norm(n) == c)
}

fn host_port(url: &str) -> Result<(String, u16)> {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split('/').next().unwrap_or(rest);
    let default = if url.starts_with("https://") { 443 } else { 80 };
    match authority.rsplit_once(':') {
        Some((host, port)) if !host.ends_with(']') || authority.starts_with('[') => Ok((
            host.to_string(),
            port.parse().with_context(|| format!("port in {url:?}"))?,
        )),
        _ if authority.is_empty() => bail!("{url:?} has no host"),
        _ => Ok((authority.to_string(), default)),
    }
}

fn free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr: SocketAddr = listener.local_addr()?;
    drop(listener);
    // Make sure nothing grabbed it in between, best effort.
    let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(1));
    Ok(addr.port())
}

pub fn multipart(boundary: &str, field: &str, filename: &str, data: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(data.len() + 256);
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{filename}\"\r\nContent-Type: application/zip\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

/// Rewrites the project tags of every document and fact in a transfer archive.
pub fn retag_archive(archive: &[u8], map: &Mapping) -> Result<Vec<u8>> {
    let mut input = zip::ZipArchive::new(Cursor::new(archive)).context("read transfer archive")?;
    let mut output = zip::ZipWriter::new(Cursor::new(Vec::with_capacity(archive.len())));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for index in 0..input.len() {
        let mut entry = input.by_index(index)?;
        let name = entry.name()?.to_string();
        let mut bytes = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut bytes)?;
        if name.starts_with("documents/") && name.ends_with(".json") {
            let mut doc: Value =
                serde_json::from_slice(&bytes).with_context(|| format!("parse {name}"))?;
            retag_value(&mut doc, map);
            if let Some(facts) = doc.get_mut("facts").and_then(Value::as_array_mut) {
                facts.iter_mut().for_each(|fact| retag_value(fact, map));
            }
            bytes = serde_json::to_vec(&doc)?;
        }
        output.start_file(name, options)?;
        output.write_all(&bytes)?;
    }
    Ok(output.finish()?.into_inner())
}

fn retag_value(value: &mut Value, map: &Mapping) {
    if let Some(tags) = value.get_mut("tags").filter(|t| t.is_array()) {
        let old: Vec<String> = serde_json::from_value(tags.clone()).unwrap_or_default();
        *tags = serde_json::to_value(map.retag(&old)).unwrap_or_default();
    }
}

/// The documents one copy sends, and those it leaves because the destination has them.
struct Plan {
    send: Vec<Document>,
    present: usize,
}

impl Plan {
    fn build(from: &Server, to: &Server, map: &Mapping) -> Result<Plan> {
        let held = to.documents()?;
        let ids: HashSet<&str> = held.iter().map(|d| d.id.as_str()).collect();
        let hashes: HashSet<&str> = held
            .iter()
            .filter_map(|d| d.content_hash.as_deref())
            .collect();
        let mut plan = Plan {
            send: Vec::new(),
            present: 0,
        };
        let mut docs = from.documents()?;
        docs.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        for doc in docs {
            if !map.selects(&doc.tags) {
                continue;
            }
            if ids.contains(doc.id.as_str())
                || doc
                    .content_hash
                    .as_deref()
                    .is_some_and(|h| hashes.contains(h))
            {
                plan.present += 1;
            } else {
                plan.send.push(doc);
            }
        }
        plan.send.truncate(map.limit.unwrap_or(usize::MAX));
        Ok(plan)
    }

    fn execute(&self, from: &Server, to: &Server, map: &Mapping, dry_run: bool) -> Result<Report> {
        let mut report = Report {
            present: self.present,
            ..Report::default()
        };
        println!(
            "{} -> {}: {} document(s) to copy, {} already there",
            from.label,
            to.label,
            self.send.len(),
            self.present
        );
        for doc in &self.send {
            let before = doc.tags.join(",");
            let after = map.retag(&doc.tags).join(",");
            let tags = if before == after {
                before
            } else {
                format!("{before} -> {after}")
            };
            println!(
                "  {} {:>4} memories  {tags}",
                if dry_run { "would copy" } else { "copy" },
                doc.memory_unit_count
            );
            report.memories += doc.memory_unit_count;
        }
        if dry_run {
            return Ok(report);
        }
        for batch in self.send.chunks(BATCH) {
            let ids: Vec<String> = batch.iter().map(|d| d.id.clone()).collect();
            let result = from
                .export(&ids)
                .and_then(|a| retag_archive(&a, map))
                .and_then(|a| to.import(&a));
            match result {
                Ok(meta) => {
                    let imported = meta["imported"]
                        .as_u64()
                        .or_else(|| meta["documents_imported"].as_u64());
                    report.copied += imported.map_or(batch.len(), |n| n as usize);
                    println!("  imported {} ({meta})", batch.len());
                }
                Err(err) => {
                    eprintln!("error: {err:#}");
                    report.failed += batch.len();
                }
            }
        }
        println!(
            "{} -> {}: copied {}, already there {}, failed {}",
            from.label, to.label, report.copied, report.present, report.failed
        );
        Ok(report)
    }
}

#[derive(Default)]
struct Report {
    copied: usize,
    present: usize,
    failed: usize,
    memories: usize,
}

impl Report {
    fn exit_code(&self) -> i32 {
        i32::from(self.failed > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_follow_omp() {
        assert_eq!(
            project_tag("~/Projects/_myself/HyperFPS/").unwrap(),
            "project:hyperfps"
        );
        assert_eq!(project_tag("project:x").unwrap(), "project:x");
        assert!(project_tag("project:").is_err());
        assert!(project_tag("/").is_err());
    }

    #[test]
    fn mapping_renames_and_inverts() {
        let map = Mapping::new(&["~/a/app=~/b/web".into()], false).unwrap();
        assert!(map.selects(&["project:app".into()]));
        assert!(!map.selects(&["project:web".into()]));
        assert_eq!(
            map.retag(&["project:app".into(), "x".into()]),
            vec!["project:web", "x"]
        );
        let back = map.inverse();
        assert!(back.selects(&["project:web".into()]));
        assert!(Mapping::new(&[], false).is_err());
        assert!(Mapping::new(&[], true).unwrap().selects(&[]));
    }

    #[test]
    fn reads_hindsight_settings() {
        let yaml = "memory:\n  backend: hindsight\nhindsight:\n  apiUrl: http://localhost:9999\n  bankId: \"b\"\ntask:\n  apiUrl: nope\n";
        assert_eq!(
            hindsight_settings(yaml),
            (Some("http://localhost:9999".into()), Some("b".into()), None)
        );
    }

    #[test]
    fn recognises_own_names() {
        let names: Vec<String> = ["localhost", "asbjorn", "asbjorn.risk-pirarucu.ts.net.", "100.107.105.46"].map(String::from).to_vec();
        assert!(is_own_name("ASBJORN.risk-pirarucu.ts.net", &names));
        assert!(is_own_name("100.107.105.46", &names));
        assert!(is_own_name("localhost.", &names));
        assert!(!is_own_name("cred-jv6lmqwn31.risk-pirarucu.ts.net", &names));
        assert!(!is_own_name("", &names));
        assert!(own_names().iter().any(|n| n == "localhost"));
        let me = hostname().expect("hostname");
        let common = Common { bank: None, remote_url: None, ssh: PathBuf::from("/nonexistent/ssh"), ssh_arg: Vec::new() };
        assert!(names_this_host(&format!("someone@{me}"), &common));
        assert!(!names_this_host("no-such-host.invalid", &common));
    }

    #[test]
    fn host_port_parses() {
        assert_eq!(
            host_port("http://localhost:8888").unwrap(),
            ("localhost".into(), 8888)
        );
        assert_eq!(host_port("https://h/x").unwrap(), ("h".into(), 443));
    }

    #[test]
    fn retags_archive() {
        let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let o = zip::write::SimpleFileOptions::default();
        w.start_file("manifest.json", o).unwrap();
        w.write_all(b"{}").unwrap();
        w.start_file("documents/000000.json", o).unwrap();
        w.write_all(br#"{"id":"d","tags":["project:app"],"facts":[{"tags":["project:app","k"]}]}"#)
            .unwrap();
        let archive = w.finish().unwrap().into_inner();
        let map = Mapping::new(&["app=web".into()], false).unwrap();
        let out = retag_archive(&archive, &map).unwrap();
        let mut z = zip::ZipArchive::new(Cursor::new(out)).unwrap();
        let mut s = String::new();
        z.by_name("documents/000000.json")
            .unwrap()
            .read_to_string(&mut s)
            .unwrap();
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["tags"], serde_json::json!(["project:web"]));
        assert_eq!(
            v["facts"][0]["tags"],
            serde_json::json!(["project:web", "k"])
        );
        assert_eq!(z.len(), 2);
    }

    #[test]
    fn multipart_wraps_file() {
        let body = multipart("B", "file", "t.zip", b"xy");
        let text = String::from_utf8(body).unwrap();
        assert!(text.starts_with(
            "--B\r\nContent-Disposition: form-data; name=\"file\"; filename=\"t.zip\""
        ));
        assert!(text.ends_with("\r\n\r\nxy\r\n--B--\r\n"));
    }
}
