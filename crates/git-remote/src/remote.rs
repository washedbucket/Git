//! Remotes over smart HTTP(S), through the Cascade network stack (so the network policy, the firewall, a proxy and
//! TLS apply to every request): listing a remote's references, fetching (with negotiation, so only missing objects
//! come), cloning, and pushing (only the objects the remote lacks, with the server's per-reference report). SSH
//! remotes are not spoken; use the HTTPS address of the same repository.

use crate::object::{Kind, Signature, parse_tree};
use crate::oid::Oid;
use crate::protocol::{Advertisement, FLUSH, Packet, Reader, SideBand, pkt, pkt_line};
use crate::repo::Repository;
use anyhow::{Context, Result, bail, ensure};
use netwrd::client::Client;
use std::collections::HashSet;
use std::path::Path;

const AGENT: &str = concat!("git/2.0-cascade-", env!("CARGO_PKG_VERSION"));
/// The largest pack accepted from a server.
const MAX_PACK: usize = 4 << 30;

/// A user name and password or token for HTTPS remotes.
#[derive(Clone)]
pub struct Auth {
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Auth({}, ***)", self.username)
    }
}

/// `+refs/heads/*:refs/remotes/origin/*` and its plain forms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refspec {
    pub force: bool,
    pub src: String,
    pub dst: String,
}

impl Refspec {
    pub fn parse(text: &str) -> Result<Self> {
        let (force, rest) = match text.strip_prefix('+') {
            Some(r) => (true, r),
            None => (false, text),
        };
        let (src, dst) = rest.split_once(':').unwrap_or((rest, ""));
        ensure!(
            src.matches('*').count() <= 1 && src.matches('*').count() == dst.matches('*').count(),
            "{text} is not a valid refspec"
        );
        Ok(Self { force, src: src.to_string(), dst: dst.to_string() })
    }

    /// Where `name` goes under this refspec, if it matches.
    pub fn map(&self, name: &str) -> Option<String> {
        match self.src.split_once('*') {
            Some((prefix, suffix)) => {
                let middle = name.strip_prefix(prefix)?.strip_suffix(suffix)?;
                Some(self.dst.replacen('*', middle, 1))
            }
            None => (name == self.src).then(|| self.dst.clone()),
        }
    }
}

/// Splits `https://user:token@host/path` into the address without credentials and the credentials.
pub fn split_credentials(url: &str) -> Result<(String, Option<Auth>)> {
    let mut parsed = url::Url::parse(url).with_context(|| format!("{url} is not a URL"))?;
    match parsed.scheme() {
        "https" | "http" => {}
        "ssh" | "git+ssh" | "ssh+git" => {
            bail!("{url} is an SSH address; the built-in git speaks HTTPS, so use the HTTPS address of the repository")
        }
        "git" => bail!("{url} uses the unencrypted git protocol; use the HTTPS address of the repository"),
        other => bail!("{other} remotes are not supported; use an HTTPS address"),
    }
    let auth = (!parsed.username().is_empty()).then(|| Auth {
        username: percent_decode(parsed.username()),
        password: percent_decode(parsed.password().unwrap_or("")),
    });
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    Ok((parsed.as_str().trim_end_matches('/').to_string(), auth))
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(v) =
                u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..(i + 3).min(bytes.len())]).unwrap_or(""), 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `scp`-like `git@host:owner/repo.git` addresses, turned into their HTTPS form when the host is a known forge.
pub fn https_form(url: &str) -> Option<String> {
    if url.contains("://") {
        return None;
    }
    let (user_host, path) = url.split_once(':')?;
    let host = user_host.rsplit('@').next()?;
    if host.contains('/') || path.starts_with("//") {
        return None;
    }
    Some(format!("https://{host}/{}", path.trim_start_matches('/')))
}

fn with_auth(request: netwrd::client::RequestBuilder, auth: Option<&Auth>) -> netwrd::client::RequestBuilder {
    match auth {
        Some(a) => request.basic(&a.username, &a.password),
        None => request,
    }
}

async fn checked(response: netwrd::client::Response, url: &str) -> Result<netwrd::client::Response> {
    match response.status {
        200..=299 => Ok(response),
        401 => bail!("{url} asks for a sign-in; give a user name and a token (for GitHub, a personal access token)"),
        403 => bail!("{url} refused access (403); check that the token may read (or write) this repository"),
        404 => bail!("{url} was not found (404); check the address, and the token if the repository is private"),
        _ => Err(response.success().await.err().unwrap_or_else(|| anyhow::anyhow!("the request to {url} failed"))),
    }
}

/// The references a remote has, for a service (`git-upload-pack` to fetch, `git-receive-pack` to push).
pub async fn advertisement(client: &Client, url: &str, service: &str, auth: Option<&Auth>) -> Result<Advertisement> {
    let address = format!("{url}/info/refs?service={service}");
    let request = with_auth(
        client.get(&address).header("user-agent", AGENT).header("accept", "*/*").header("pragma", "no-cache"),
        auth,
    );
    let response = checked(request.send().await?, url).await?;
    let content_type = response.headers.get("content-type").unwrap_or_default().to_string();
    let body = response.bytes(64 << 20).await?;
    ensure!(
        content_type.starts_with(&format!("application/x-{service}-advertisement"))
            || body.starts_with(b"001e# service="),
        "{url} is not a git repository served over smart HTTP"
    );
    Advertisement::parse(&body, service)
}

/// Like [`advertisement`], but when stored credentials are refused it tries once without them: a public repository
/// must not become unreadable because some unrelated token is set. Returns the credentials that worked.
async fn advertise(
    client: &Client,
    url: &str,
    service: &str,
    auth: Option<Auth>,
) -> Result<(Advertisement, Option<Auth>)> {
    match advertisement(client, url, service, auth.as_ref()).await {
        Err(error) if auth.is_some() && format!("{error:#}").contains("sign-in") => {
            match advertisement(client, url, service, None).await {
                Ok(ad) => Ok((ad, None)),
                Err(_) => Err(error.context("the credentials given were refused")),
            }
        }
        other => other.map(|ad| (ad, auth)),
    }
}

/// Sends a request to a service and reads its answer packet by packet: `on_packet` gets each one, and raw bytes after
/// the last packet (a pack without side band) go to `rest`.
async fn rpc(
    client: &Client,
    url: &str,
    service: &str,
    body: Vec<u8>,
    auth: Option<&Auth>,
    mut on_packet: impl FnMut(Packet) -> Result<bool>,
) -> Result<Vec<u8>> {
    let address = format!("{url}/{service}");
    let request = with_auth(
        client
            .post(&address)
            .header("user-agent", AGENT)
            .header("content-type", &format!("application/x-{service}-request"))
            .header("accept", &format!("application/x-{service}-result"))
            .body(body)
            .timeout(std::time::Duration::from_secs(600)),
        auth,
    );
    let mut response = checked(request.send().await?, url).await?;
    let mut reader = Reader::default();
    let mut raw = false;
    let mut rest = Vec::new();
    let mut total = 0usize;
    while let Some(chunk) = response.body.chunk().await? {
        total += chunk.len();
        ensure!(total <= MAX_PACK, "the server sent more than {} GiB", MAX_PACK >> 30);
        if raw {
            rest.extend_from_slice(&chunk);
            continue;
        }
        reader.feed(&chunk);
        loop {
            // A raw pack starts with "PACK", which is not a valid packet length.
            if reader.remaining().starts_with(b"PACK") {
                raw = true;
                rest.extend_from_slice(&reader.take_rest());
                break;
            }
            match reader.next()? {
                Some(packet) => {
                    if !on_packet(packet)? {
                        raw = true;
                        rest.extend_from_slice(&reader.take_rest());
                        break;
                    }
                }
                None => break,
            }
        }
    }
    Ok(rest)
}

#[derive(Debug, Clone, Default)]
pub struct FetchReport {
    /// (reference, old value, new value) for every reference that changed.
    pub updated: Vec<(String, Option<Oid>, Option<Oid>)>,
    pub objects: usize,
    pub progress: String,
}

/// The fetch refspecs of a remote, or git's default for it.
fn fetch_specs(repo: &Repository, remote: &str) -> Result<Vec<Refspec>> {
    let specs = repo.config.get_all(&format!("remote.{remote}.fetch"));
    if specs.is_empty() {
        return Ok(vec![Refspec::parse(&format!("+refs/heads/*:refs/remotes/{remote}/*"))?]);
    }
    specs.into_iter().map(Refspec::parse).collect()
}

pub fn remote_url(repo: &Repository, remote: &str) -> Result<String> {
    crate::refs::check_name(&format!("refs/remotes/{remote}"))?;
    let url = repo
        .config
        .get(&format!("remote.{remote}.url"))
        .with_context(|| format!("there is no remote named {remote}"))?;
    Ok(https_form(url).unwrap_or_else(|| url.to_string()))
}

/// Commits to tell the server we have: the tips of our references and their recent history.
fn haves(repo: &Repository, limit: usize) -> Result<Vec<Oid>> {
    let mut tips: Vec<Oid> = repo.refs.list("refs/")?.into_iter().map(|(_, o)| o).collect();
    if let Some(head) = repo.head()? {
        tips.push(head);
    }
    tips.sort();
    tips.dedup();
    let tips: Vec<Oid> = tips.into_iter().filter(|o| matches!(repo.peel(o), Ok((Kind::Commit, _)))).collect();
    if tips.is_empty() {
        return Ok(Vec::new());
    }
    let walked = crate::revwalk::log(repo, &tips, &[], None, limit)?;
    Ok(walked.into_iter().map(|(o, _)| o).collect())
}

/// Downloads the objects for `wants` into the repository; returns the number of objects and the server's progress.
async fn download(
    repo: &Repository,
    client: &Client,
    url: &str,
    ad: &Advertisement,
    wants: &[Oid],
    auth: Option<&Auth>,
) -> Result<(usize, String)> {
    let mut wants: Vec<Oid> = wants.iter().copied().filter(|o| !repo.odb.contains(o)).collect();
    wants.sort();
    wants.dedup();
    if wants.is_empty() {
        return Ok((0, String::new()));
    }
    let band = if ad.has("side-band-64k") {
        Some("side-band-64k")
    } else if ad.has("side-band") {
        Some("side-band")
    } else {
        None
    };
    let mut caps: Vec<&str> = Vec::new();
    caps.extend(band);
    for cap in ["ofs-delta", "include-tag", "no-progress"] {
        if ad.has(cap) && !(cap == "no-progress" && band.is_none()) {
            caps.push(cap);
        }
    }
    let agent = format!("agent={AGENT}");
    if ad.has("agent") {
        caps.push(&agent);
    }
    let mut body = Vec::new();
    for (i, want) in wants.iter().enumerate() {
        if i == 0 {
            body.extend(pkt_line(&format!("want {want} {}\n", caps.join(" "))));
        } else {
            body.extend(pkt_line(&format!("want {want}\n")));
        }
    }
    body.extend_from_slice(FLUSH);
    for have in haves(repo, 256)? {
        body.extend(pkt_line(&format!("have {have}\n")));
    }
    body.extend(pkt_line("done\n"));
    let mut pack = Vec::new();
    let mut side = SideBand::default();
    let mut negotiating = true;
    let rest = rpc(client, url, "git-upload-pack", body, auth, |packet| match packet {
        Packet::Data(data) => {
            if negotiating && (data.starts_with(b"NAK") || data.starts_with(b"ACK ")) {
                return Ok(true);
            }
            if negotiating && data.starts_with(b"ERR ") {
                bail!("the server refused: {}", String::from_utf8_lossy(&data[4..]).trim());
            }
            negotiating = false;
            if band.is_none() {
                pack.extend_from_slice(&data);
                return Ok(false);
            }
            side.packet(&data, &mut pack)?;
            Ok(true)
        }
        Packet::Flush => Ok(true),
        _ => Ok(true),
    })
    .await?;
    pack.extend_from_slice(&rest);
    ensure!(!pack.is_empty(), "the server sent no objects");
    let indexed = crate::pack::index(&pack, &|oid| repo.odb.find(oid))?;
    let count = indexed.objects.len();
    repo.odb.add_pack(&pack, &indexed)?;
    Ok((count, side.progress))
}

/// `git fetch <remote>`: new objects come down and the remote-tracking references move (forced where the refspec
/// says `+`). With `prune`, remote-tracking references the remote no longer has are deleted. Tags pointing into what
/// was fetched come along.
pub async fn fetch(
    repo: &Repository,
    client: &Client,
    remote: &str,
    auth: Option<&Auth>,
    prune: bool,
) -> Result<FetchReport> {
    let (url, url_auth) = split_credentials(&remote_url(repo, remote)?)?;
    let (ad, auth) = advertise(client, &url, "git-upload-pack", auth.cloned().or(url_auth)).await?;
    let specs = fetch_specs(repo, remote)?;
    let mut planned: Vec<(String, Oid, bool)> = Vec::new();
    for (name, oid) in &ad.refs {
        for spec in &specs {
            if let Some(dst) = spec.map(name) {
                planned.push((dst, *oid, spec.force));
            }
        }
    }
    let wants: Vec<Oid> = planned.iter().map(|(_, o, _)| *o).collect();
    let (objects, progress) = download(repo, client, &url, &ad, &wants, auth.as_ref()).await?;
    let who = repo.signature("committer").unwrap_or_else(|_| Signature::now("cascade", "cascade@localhost"));
    let mut report = FetchReport { objects, progress, ..FetchReport::default() };
    for (dst, oid, force) in planned {
        let old = repo.refs.resolve(&dst)?;
        if old == Some(oid) {
            // not a fast-forward and not forced: left alone, as git does
            continue;
        }
        if let Some(old) = old
            && !force
            && !crate::revwalk::is_ancestor(repo, old, oid).unwrap_or(false)
        {
            continue;
        }
        repo.refs.update(
            &dst,
            oid,
            None,
            &who,
            &format!("fetch {remote}: {}", if old.is_none() { "storing head" } else { "fast-forward" }),
        )?;
        report.updated.push((dst, old, Some(oid)));
    }
    // Tags whose objects are here now.
    for (name, oid) in ad.refs.iter().filter(|(n, _)| n.starts_with("refs/tags/")) {
        if repo.refs.resolve(name)?.is_none() && repo.odb.contains(oid) {
            repo.refs.update(name, *oid, Some(None), &who, &format!("fetch {remote}: storing tag"))?;
            report.updated.push((name.clone(), None, Some(*oid)));
        }
    }
    if prune {
        let advertised: HashSet<String> =
            ad.refs.iter().flat_map(|(n, _)| specs.iter().filter_map(|s| s.map(n))).collect();
        for spec in specs.iter().filter(|s| s.dst.contains('*')) {
            let prefix = spec.dst.split('*').next().unwrap_or_default();
            for (name, oid) in repo.refs.list(prefix)? {
                if !advertised.contains(&name) && !name.ends_with("/HEAD") {
                    repo.refs.delete(&name)?;
                    report.updated.push((name, Some(oid), None));
                }
            }
        }
    }
    if let Some(target) = &ad.head_target
        && let Some(local) = specs.iter().find_map(|s| s.map(target))
    {
        let head_ref = format!("refs/remotes/{remote}/HEAD");
        if repo.refs.read(&head_ref)?.is_none() && local.starts_with("refs/remotes/") {
            let _ = repo.refs.set_symbolic(&head_ref, &local);
        }
    }
    let fetch_head: String = ad
        .refs
        .iter()
        .filter(|(n, _)| n.starts_with("refs/heads/"))
        .map(|(n, o)| {
            let short = n.trim_start_matches("refs/heads/");
            let merge = ad.head_target.as_deref() == Some(n.as_str());
            format!("{o}\t{}\tbranch '{short}' of {url}\n", if merge { "" } else { "not-for-merge" })
        })
        .collect();
    let _ = std::fs::write(repo.git_dir.join("FETCH_HEAD"), fetch_head);
    Ok(report)
}

/// `git clone <url> <dir>`: a new repository with `origin`, its objects, a local branch for the remote's default
/// branch (or `branch`), and the files checked out.
pub async fn clone(
    client: &Client,
    url: &str,
    dir: &Path,
    auth: Option<&Auth>,
    branch: Option<&str>,
) -> Result<Repository> {
    let (clean_url, url_auth) = split_credentials(&https_form(url).unwrap_or_else(|| url.to_string()))?;
    ensure!(
        !dir.exists() || std::fs::read_dir(dir)?.next().is_none(),
        "{} already exists and is not empty",
        dir.display()
    );
    let (ad, auth) = advertise(client, &clean_url, "git-upload-pack", auth.cloned().or(url_auth)).await?;
    let default = branch
        .map(|b| format!("refs/heads/{b}"))
        .or_else(|| ad.head_target.clone())
        .or_else(|| ad.refs.iter().find(|(n, _)| n.starts_with("refs/heads/")).map(|(n, _)| n.clone()));
    let short = default.as_deref().and_then(|d| d.strip_prefix("refs/heads/")).unwrap_or("main").to_string();
    let mut repo = Repository::init(dir, false, &short)?;
    let config = repo.common_dir.join("config");
    crate::config::set(&config, "remote.origin.url", Some(&clean_url))?;
    crate::config::set(&config, "remote.origin.fetch", Some("+refs/heads/*:refs/remotes/origin/*"))?;
    repo.reload_config();
    if ad.refs.is_empty() {
        // an empty repository
        return Ok(repo);
    }
    fetch(&repo, client, "origin", auth.as_ref(), false).await?;
    let start =
        default.as_deref().and_then(|d| ad.get(d)).with_context(|| format!("the remote has no branch {short}"))?;
    let who = repo.signature("committer").unwrap_or_else(|_| Signature::now("cascade", "cascade@localhost"));
    repo.refs.update(&format!("refs/heads/{short}"), start, Some(None), &who, &format!("clone: from {clean_url}"))?;
    crate::config::set(&config, &format!("branch.{short}.remote"), Some("origin"))?;
    crate::config::set(&config, &format!("branch.{short}.merge"), Some(&format!("refs/heads/{short}")))?;
    repo.reload_config();
    let tree = repo.flatten(&repo.commit(&start)?.tree)?;
    crate::ops::switch_trees(&repo, &crate::repo::Flat::new(), &tree, true)?;
    Ok(repo)
}

#[derive(Debug, Clone)]
pub struct PushReport {
    pub reference: String,
    pub old: Option<Oid>,
    pub new: Oid,
    pub objects: usize,
    pub progress: String,
}

/// Every object reachable from `tips` that is not reachable from `known` (which the remote is known to have).
pub fn objects_to_send(repo: &Repository, tips: &[Oid], known: &[Oid]) -> Result<Vec<(Kind, Vec<u8>)>> {
    let known: Vec<Oid> = known.iter().copied().filter(|o| repo.odb.contains(o)).collect();
    let commits = crate::revwalk::log(repo, tips, &known, None, usize::MAX)?;
    // Trees and blobs the remote has: everything under the commits at the edge of what it has.
    let mut have: HashSet<Oid> = HashSet::new();
    let mut edge: Vec<Oid> = known.clone();
    for (_, commit) in &commits {
        edge.extend(commit.parents.iter().filter(|p| !commits.iter().any(|(o, _)| o == *p)));
    }
    edge.sort();
    edge.dedup();
    for oid in edge {
        if let Ok(commit) = repo.commit(&oid) {
            mark_tree(repo, commit.tree, &mut have)?;
        }
    }
    let mut out = Vec::new();
    let mut sent: HashSet<Oid> = HashSet::new();
    for (oid, commit) in commits.iter().rev() {
        out.push((Kind::Commit, repo.odb.read_kind(oid, Kind::Commit)?));
        collect_tree(repo, commit.tree, &have, &mut sent, &mut out)?;
    }
    Ok(out)
}

fn mark_tree(repo: &Repository, tree: Oid, have: &mut HashSet<Oid>) -> Result<()> {
    if !have.insert(tree) {
        return Ok(());
    }
    for entry in parse_tree(&repo.odb.read_kind(&tree, Kind::Tree)?)? {
        if entry.is_tree() {
            mark_tree(repo, entry.oid, have)?;
        } else if entry.mode != crate::object::mode::GITLINK {
            have.insert(entry.oid);
        }
    }
    Ok(())
}

fn collect_tree(
    repo: &Repository,
    tree: Oid,
    have: &HashSet<Oid>,
    sent: &mut HashSet<Oid>,
    out: &mut Vec<(Kind, Vec<u8>)>,
) -> Result<()> {
    if have.contains(&tree) || !sent.insert(tree) {
        return Ok(());
    }
    let data = repo.odb.read_kind(&tree, Kind::Tree)?;
    let entries = parse_tree(&data)?;
    out.push((Kind::Tree, data));
    for entry in entries {
        if entry.is_tree() {
            collect_tree(repo, entry.oid, have, sent, out)?;
        } else if entry.mode != crate::object::mode::GITLINK && !have.contains(&entry.oid) && sent.insert(entry.oid) {
            out.push((Kind::Blob, repo.odb.read_kind(&entry.oid, Kind::Blob)?));
        }
    }
    Ok(())
}

/// How a push treats what the remote already has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushMode {
    /// Only fast-forwards.
    Safe,
    /// Overwrite whatever is there.
    Force,
    /// Overwrite only if the remote still has what the remote-tracking branch says (`--force-with-lease`).
    Lease,
    /// Remove the branch on the remote (`--delete`).
    Delete,
}

/// `git push <remote> <local>:<remote_branch>`: refuses to overwrite commits the remote has that are not here
/// unless `force`.
pub async fn push(
    repo: &Repository,
    client: &Client,
    remote: &str,
    local: &str,
    remote_branch: &str,
    auth: Option<&Auth>,
    force: bool,
) -> Result<PushReport> {
    push_with(repo, client, remote, local, remote_branch, auth, if force { PushMode::Force } else { PushMode::Safe })
        .await
}

pub async fn push_with(
    repo: &Repository,
    client: &Client,
    remote: &str,
    local: &str,
    remote_branch: &str,
    auth: Option<&Auth>,
    mode: PushMode,
) -> Result<PushReport> {
    let overwrite = mode != PushMode::Safe;
    let delete = mode == PushMode::Delete;
    let (url, url_auth) = split_credentials(&remote_url(repo, remote)?)?;
    let auth = auth.cloned().or(url_auth);
    let new = if delete { Oid::ZERO } else { crate::revparse::commit(repo, local)? };
    let reference = if remote_branch.starts_with("refs/") {
        remote_branch.to_string()
    } else {
        format!("refs/heads/{remote_branch}")
    };
    crate::refs::check_name(&reference)?;
    let ad = advertisement(client, &url, "git-receive-pack", auth.as_ref()).await?;
    let old = ad.get(&reference);
    if delete {
        ensure!(old.is_some(), "the remote has no {reference} to delete");
    }
    if mode == PushMode::Lease {
        let short = reference.strip_prefix("refs/heads/").unwrap_or(&reference);
        let expected = repo.refs.resolve(&format!("refs/remotes/{remote}/{short}"))?;
        ensure!(
            old == expected,
            "stale info: {reference} on the remote is not what the remote-tracking branch says; fetch first"
        );
    }
    if old == Some(new) {
        return Ok(PushReport { reference, old, new, objects: 0, progress: "everything up to date".into() });
    }
    if let Some(old) = old
        && !overwrite
    {
        ensure!(
            repo.odb.contains(&old) && crate::revwalk::is_ancestor(repo, old, new)?,
            "the remote has commits on {reference} that are not here; fetch and merge them first (or push with force)"
        );
    }
    let known: Vec<Oid> = ad.refs.iter().map(|(_, o)| *o).collect();
    let objects = if delete { Vec::new() } else { objects_to_send(repo, &[new], &known)? };
    let pack = if delete { Vec::new() } else { crate::pack::write(&objects)? };
    let band = ad.has("side-band-64k");
    let mut caps = vec!["report-status"];
    if band {
        caps.push("side-band-64k");
    }
    let agent = format!("agent={AGENT}");
    if ad.has("agent") {
        caps.push(&agent);
    }
    let mut body = Vec::new();
    let mut command = format!("{} {new} {reference}", old.unwrap_or(Oid::ZERO)).into_bytes();
    command.push(0);
    command.extend_from_slice(caps.join(" ").as_bytes());
    command.push(b'\n');
    body.extend(pkt(&command));
    body.extend_from_slice(FLUSH);
    body.extend_from_slice(&pack);
    let mut side = SideBand::default();
    let mut report = Vec::new();
    rpc(client, &url, "git-receive-pack", body, auth.as_ref(), |packet| {
        if let Packet::Data(data) = packet {
            if band {
                side.packet(&data, &mut report)?;
            } else {
                report.extend(pkt(&data));
            }
        }
        Ok(true)
    })
    .await?;
    let mut reader = Reader::default();
    reader.feed(&report);
    let mut unpacked = false;
    let mut result: Option<Result<()>> = None;
    while let Some(packet) = reader.next()? {
        let Packet::Data(line) = packet else { continue };
        let line = String::from_utf8_lossy(&line).trim_end().to_string();
        if let Some(status) = line.strip_prefix("unpack ") {
            ensure!(status == "ok", "the remote could not unpack what was sent: {status}");
            unpacked = true;
        } else if let Some(name) = line.strip_prefix("ok ") {
            if name == reference {
                result = Some(Ok(()));
            }
        } else if let Some(rest) = line.strip_prefix("ng ") {
            let (name, why) = rest.split_once(' ').unwrap_or((rest, "rejected"));
            if name == reference {
                result = Some(Err(anyhow::anyhow!("the remote rejected {name}: {why}")));
            }
        }
    }
    ensure!(
        unpacked,
        "the remote did not report on the push{}",
        if side.progress.is_empty() { String::new() } else { format!(": {}", side.progress.trim()) }
    );
    result.unwrap_or_else(|| Err(anyhow::anyhow!("the remote did not say whether {reference} was updated")))?;
    // The remote-tracking reference follows, as after a fetch.
    if let Some(short) = reference.strip_prefix("refs/heads/") {
        let who = repo.signature("committer").unwrap_or_else(|_| Signature::now("cascade", "cascade@localhost"));
        if delete {
            let _ = repo.refs.delete(&format!("refs/remotes/{remote}/{short}"));
            return Ok(PushReport { reference, old, new, objects: 0, progress: side.progress });
        }
        let _ = repo.refs.update(&format!("refs/remotes/{remote}/{short}"), new, None, &who, "update by push");
    }
    Ok(PushReport { reference, old, new, objects: objects.len(), progress: side.progress })
}

/// `git ls-remote`: a remote's references without fetching.
pub async fn ls_remote(client: &Client, url: &str, auth: Option<&Auth>) -> Result<Vec<(String, Oid)>> {
    let (clean, url_auth) = split_credentials(&https_form(url).unwrap_or_else(|| url.to_string()))?;
    Ok(advertise(client, &clean, "git-upload-pack", auth.cloned().or(url_auth)).await?.0.refs)
}

/// The commit message a pull's merge gets.
pub fn pull_label(remote: &str, branch: &str) -> String {
    format!("branch '{branch}' of {remote}")
}

/// Checks that the commit a ref names exists here (after a fetch) — a cheap guard used by pull.
pub fn have_commit(repo: &Repository, oid: &Oid) -> bool {
    repo.odb.contains(oid) && matches!(repo.odb.read(oid).map(|o| o.kind), Ok(Kind::Commit))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refspecs_map_names() {
        let spec = Refspec::parse("+refs/heads/*:refs/remotes/origin/*").unwrap();
        assert!(spec.force);
        assert_eq!(spec.map("refs/heads/feature/x").as_deref(), Some("refs/remotes/origin/feature/x"));
        assert_eq!(spec.map("refs/tags/v1"), None);
    }

    #[test]
    fn credentials_leave_the_address() {
        let (url, auth) = split_credentials("https://me:se%40cret@example.com/a/b.git/").unwrap();
        assert_eq!(url, "https://example.com/a/b.git");
        let auth = auth.unwrap();
        assert_eq!((auth.username.as_str(), auth.password.as_str()), ("me", "se@cret"));
        assert!(split_credentials("ssh://git@example.com/a.git").is_err());
        assert_eq!(https_form("git@github.com:owner/repo.git").as_deref(), Some("https://github.com/owner/repo.git"));
    }
}
