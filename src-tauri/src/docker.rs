use serde::{Deserialize, Serialize};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;
use std::time::{Duration, Instant};

/// DOCKER_HOST of the profile selected in the UI. Docker commands run against it so
/// every list/action follows the active Colima profile.
static ENDPOINT: RwLock<Option<String>> = RwLock::new(None);
/// Container client for the selected profile. Colima's own `nerdctl` path is preferred
/// for containerd profiles; docker-runtime profiles only have the Docker CLI.
static CLIENT: RwLock<Client> = RwLock::new(Client::Docker);
/// Profile the two above describe. A late answer about another profile must not rewrite
/// them, because the user may have switched while that command was in flight.
static ACTIVE_PROFILE: RwLock<String> = RwLock::new(String::new());

#[derive(Clone)]
enum Client {
    Docker,
    ColimaNerdctl(String),
}

pub fn set_endpoint(host: Option<String>) {
    if let Ok(mut slot) = ENDPOINT.write() {
        *slot = host;
    }
    // A different daemon has different sizes; never answer with the previous profile's.
    invalidate_disk_usage();
}

/// Chooses how container commands reach this profile.
pub fn set_client(runtime: &str, profile: &str) {
    let next = if runtime.eq_ignore_ascii_case("containerd") {
        Client::ColimaNerdctl(profile.to_string())
    } else {
        Client::Docker
    };
    if let Ok(mut slot) = CLIENT.write() {
        *slot = next;
    }
    if let Ok(mut slot) = ACTIVE_PROFILE.write() {
        *slot = profile.to_string();
    }
}

/// Whether a reported socket should replace the current endpoint. Pure so the rule can be
/// tested without touching the process-wide endpoint the other tests read.
fn adopted_socket<'a>(active: &str, profile: &str, socket: &'a str, current: Option<&str>) -> Option<&'a str> {
    let socket = socket.trim();
    if socket.is_empty() || active != profile || current == Some(socket) {
        return None;
    }
    Some(socket)
}

/// A `colima status` answer that arrived after the switch it was started for. The socket
/// is colima's own convention in every normal install, so this only ever replaces the
/// guessed path with the reported one — and only while that profile is still the active
/// one, so a switch that landed first is never undone.
pub fn confirm_endpoint(profile: &str, socket: &str) {
    let active = ACTIVE_PROFILE.read().map(|p| p.clone()).unwrap_or_default();
    let current = ENDPOINT.read().ok().and_then(|slot| slot.clone());
    if let Some(socket) = adopted_socket(&active, profile, socket, current.as_deref()) {
        set_endpoint(Some(socket.to_string()));
    }
}

/// argv for the Colima-managed nerdctl client. Kept pure so it can be tested without
/// a containerd profile on the machine.
fn nerdctl_argv(profile: &str, args: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = vec!["--profile".into(), profile.into(), "nerdctl".into(), "--".into()];
    out.extend(args.iter().map(|a| a.to_string()));
    out
}

/// `docker events` argv for the live-refresh stream. The type filters keep the volume down:
/// exec, health-check and plugin events never change what a view renders. The format carries
/// only the two fields the window reads (type, action): the full event object is ~537 B per
/// line of labels and every one of them was parsed to be thrown away.
const EVENTS_ARGS: &[&str] = &[
    "events",
    "--filter", "type=container",
    "--filter", "type=image",
    "--filter", "type=network",
    "--filter", "type=volume",
    "--format", "{{.Type}}\t{{.Action}}",
];

/// Kept pure so the containerd decision is testable without touching the process-wide client.
fn events_argv_for(client: &Client) -> Option<&'static [&'static str]> {
    match client {
        Client::ColimaNerdctl(_) => None,
        Client::Docker => Some(EVENTS_ARGS),
    }
}

/// A `docker events` child for the active profile, or None on the containerd client.
/// nerdctl's stream carries only a `/tasks/exit`-style topic, has no `--since` to replay a
/// dropped connection, and no type filter, so those profiles keep the timed refresh.
pub fn events_command() -> Option<Command> {
    let client = CLIENT.read().map(|c| c.clone()).unwrap_or(Client::Docker);
    let args = events_argv_for(&client)?;
    let mut cmd = Command::new("docker");
    cmd.args(args);
    if let Some(host) = ENDPOINT.read().ok().and_then(|slot| slot.clone()) {
        cmd.env("DOCKER_HOST", host);
    }
    Some(cmd)
}

/// `docker stats <id>` argv without `--no-stream`: the child keeps emitting one JSON line
/// per second until it is killed, which is what makes the Performance panel live.
fn stats_argv(id: &str) -> Vec<&str> {
    vec!["stats", "--format", "{{json .}}", id]
}

/// A streaming stats child for every container of the active profile: the Activity view
/// reads all of them at once, and one long-lived child replaces a `--no-stream` spawn every
/// two seconds (measured: 1.06 s of child per call, thirty spawns a minute).
pub fn stats_all_command() -> Command {
    let client = CLIENT.read().map(|c| c.clone()).unwrap_or(Client::Docker);
    let args = vec!["stats", "--format", "{{json .}}"];
    match client {
        Client::Docker => docker_command(&args),
        Client::ColimaNerdctl(profile) => {
            let mut cmd = Command::new("colima");
            cmd.args(nerdctl_argv(&profile, &args));
            cmd
        }
    }
}

/// A long-running stats child for the active profile. Both clients stream: Colima's
/// nerdctl wrapper mirrors docker's `stats --format` fields and one-second interval.
pub fn stats_command(id: &str) -> Command {
    let client = CLIENT.read().map(|c| c.clone()).unwrap_or(Client::Docker);
    let args = stats_argv(id);
    match client {
        Client::Docker => docker_command(&args),
        Client::ColimaNerdctl(profile) => {
            let mut cmd = Command::new("colima");
            cmd.args(nerdctl_argv(&profile, &args));
            cmd
        }
    }
}

/// Which client answers for the active profile. Colima's nerdctl wrapper is the only
/// client a containerd profile has; the Docker CLI is the fallback everywhere else.
pub fn client_label() -> &'static str {
    match CLIENT.read().map(|c| c.clone()).unwrap_or(Client::Docker) {
        Client::Docker => "docker",
        Client::ColimaNerdctl(_) => "nerdctl",
    }
}

/// A read: list, status, inspect, log tail. Bounded by the read deadline, because a wedged
/// daemon would otherwise park this caller forever.
pub(crate) fn run_docker(args: &[&str]) -> Result<String, String> {
    run_docker_with(args, crate::proc::READ_LIMIT)
}

/// A mutation the user is waiting on: start, stop, restart, remove, update.
pub(crate) fn run_docker_action(args: &[&str]) -> Result<String, String> {
    run_docker_with(args, crate::proc::ACTION_LIMIT)
}

/// A pull or a prune: minutes of legitimate work with no interim output, so no deadline.
pub(crate) fn run_docker_wait(args: &[&str]) -> Result<String, String> {
    run_docker_with(args, crate::proc::NO_LIMIT)
}

fn run_docker_with(args: &[&str], limit: Option<Duration>) -> Result<String, String> {
    let client = CLIENT.read().map(|c| c.clone()).unwrap_or(Client::Docker);
    let mut cmd = match client {
        Client::Docker => docker_command(args),
        Client::ColimaNerdctl(profile) => {
            let mut cmd = Command::new("colima");
            cmd.args(nerdctl_argv(&profile, args));
            cmd
        }
    };
    run_output(&mut cmd, limit)
}

/// The Docker CLI with the selected profile's endpoint. Cleanup uses it as a fallback when
/// the nerdctl wrapper cannot run a command (older nerdctl builds, containerd quirks).
pub(crate) fn run_docker_cli(args: &[&str]) -> Result<String, String> {
    run_output(&mut docker_command(args), crate::proc::READ_LIMIT)
}

/// One container-client command, nerdctl first: the profile's own client (Colima's nerdctl
/// wrapper on containerd profiles) gets the call, and only when that path fails and the
/// Docker CLI is installed does the Docker client get one attempt. Returns the output and
/// the client that answered, which decides how its rows must be read.
pub(crate) fn run_client(args: &[&str]) -> (Result<String, String>, &'static str) {
    let error = match run_docker(args) {
        Ok(raw) => return (Ok(raw), client_label()),
        Err(error) => error,
    };
    if client_label() == "nerdctl" && crate::tools::which_bin("docker").is_some() {
        if let Ok(raw) = run_docker_cli(args) {
            return (Ok(raw), "docker");
        }
    }
    (Err(error), client_label())
}

fn docker_command(args: &[&str]) -> Command {
    let mut cmd = Command::new("docker");
    cmd.args(args);
    if let Some(host) = ENDPOINT.read().ok().and_then(|slot| slot.clone()) {
        cmd.env("DOCKER_HOST", host);
    }
    cmd
}

fn run_output(cmd: &mut Command, limit: Option<Duration>) -> Result<String, String> {
    let out = crate::proc::run(cmd, limit).map_err(|e| e.to_string())?;
    if !out.success {
        return Err(out.stderr);
    }
    // A successful run that printed only to stderr is never real data (e.g. the client
    // printing its usage when argv is lost). Surface it instead of rendering empty views.
    if out.stdout.trim().is_empty() && !out.stderr.is_empty() {
        return Err(out.stderr);
    }
    Ok(out.stdout)
}

#[cfg(test)]
mod client_tests {
    use super::{events_argv_for, nerdctl_argv, Client};

    #[test]
    fn colima_nerdctl_is_the_containerd_path() {
        assert_eq!(
            nerdctl_argv("work", &["ps", "-a"]),
            vec!["--profile", "work", "nerdctl", "--", "ps", "-a"]
        );
    }

    #[test]
    fn only_the_docker_client_streams_events() {
        assert!(events_argv_for(&Client::Docker).is_some());
        assert!(events_argv_for(&Client::ColimaNerdctl("work".into())).is_none());
    }

    #[test]
    fn stats_argv_streams_and_targets_one_container() {
        let args = super::stats_argv("abc123");
        assert!(!args.contains(&"--no-stream"), "the panel needs a stream, not one shot");
        assert_eq!(args.last(), Some(&"abc123"));
    }

    #[test]
    fn stats_all_keeps_each_container_of_a_shared_second() {
        // Two containers interleave on one stream; the redraw throttle must be per
        // container, or the second one would be dropped entirely.
        let line = |id: &str| {
            format!(
                "{{\"BlockIO\":\"0B / 0B\",\"CPUPerc\":\"1.5%\",\"Container\":\"{id}\",\"ID\":\"{id}\",\
                 \"MemPerc\":\"9.9%\",\"MemUsage\":\"10MiB / 2GiB\",\"Name\":\"{id}\",\
                 \"NetIO\":\"1KiB / 2KiB\",\"PIDs\":\"3\"}}\n"
            )
        };
        let stream = format!("{}{}{}{}", line("aaa"), line("aaa"), line("bbb"), line("bbb"));
        let mut seen = Vec::new();
        super::read_stats_lines_all(stream.as_bytes(), |stat| {
            seen.push(stat.id);
            true
        });
        assert_eq!(seen, vec!["aaa", "bbb"], "one sample per container per second");
    }

    #[test]
    fn stats_lines_lose_their_cursor_controls() {
        // Verbatim shape of one streaming line from `docker stats --format {{json .}}`.
        let raw = "\u{1b}[J\u{1b}[H{\"ID\":\"abc\",\"CPUPerc\":\"1.5%\"}\r";
        assert_eq!(super::strip_ansi(raw), "{\"ID\":\"abc\",\"CPUPerc\":\"1.5%\"}\r");
    }

    #[test]
    fn one_streamed_second_is_one_clean_sample() {
        let line = concat!(
            "\u{1b}[J\u{1b}[H{\"BlockIO\":\"5.17MB / 0B\",\"CPUPerc\":\"1.5%\",",
            "\"Container\":\"demo\",\"ID\":\"abc\",\"MemPerc\":\"9.9%\",",
            "\"MemUsage\":\"203MiB / 2GiB\",\"Name\":\"demo\",",
            "\"NetIO\":\"1.5MiB / 2.5MiB\",\"PIDs\":\"9\"}\r\n",
        );
        let mut seen = Vec::new();
        super::read_stats_lines(
            format!("{line}\u{1b}[K\n{line}").as_bytes(),
            |stat| { seen.push(stat); true },
        );
        assert_eq!(seen.len(), 1, "the half-second redraw must not become a second point");
        assert_eq!(seen[0].cpu, 1.5);
        assert_eq!(seen[0].mem, 203 * 1024 * 1024);
        assert_eq!(seen[0].pids, 9);
        assert!(seen[0].net_rx > 0);
    }
}

#[derive(Deserialize, Serialize, Clone)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub image: String,
    pub status: String,
    pub ports: String,
    pub created_at: String,
    pub state: String,
    pub compose_project: String,
    pub mounts: String,
}

pub fn list_containers() -> Result<Vec<Container>, String> {
    let raw = run_docker(&[
        "ps", "-a", "--format",
        "{{.ID}}\t{{.Names}}\t{{.Image}}\t{{.Status}}\t{{.Ports}}\t{{.CreatedAt}}\t{{.State}}\t{{.Label \"com.docker.compose.project\"}}\t{{.Mounts}}",
    ])?;
    Ok(raw.lines().filter_map(|line| {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 7 { return None; }
        Some(Container {
            id: f[0].into(), name: f[1].into(), image: f[2].into(), status: f[3].into(),
            ports: f[4].into(), created_at: f[5].into(), state: f[6].into(),
            compose_project: f.get(7).map(|s| s.to_string()).unwrap_or_default(),
            mounts: f.get(8).map(|s| s.to_string()).unwrap_or_default(),
        })
    }).collect())
}

#[derive(Deserialize, Serialize, Clone)]
pub struct Image {
    pub id: String,
    pub repository: String,
    pub tag: String,
    pub size: String,
    pub created: String,
}

const IMAGE_FORMAT: &str = "{{.ID}}\t{{.Repository}}\t{{.Tag}}\t{{.Size}}\t{{.CreatedSince}}";

fn parse_images(raw: &str) -> Vec<Image> {
    raw.lines().filter_map(|line| {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 5 { return None; }
        Some(Image {
            id: f[0].into(), repository: f[1].into(), tag: f[2].into(),
            size: f[3].into(), created: f[4].into(),
        })
    }).collect()
}

/// Base list plus rows it does not already hold, keyed by id+repository+tag.
fn merge_images(base: &mut Vec<Image>, extra: Vec<Image>) {
    let mut seen: std::collections::HashSet<(String, String, String)> = base
        .iter()
        .map(|i| (i.id.clone(), i.repository.clone(), i.tag.clone()))
        .collect();
    for img in extra {
        if seen.insert((img.id.clone(), img.repository.clone(), img.tag.clone())) {
            base.push(img);
        }
    }
}

/// Tagged images plus the untagged ones. Colima's nerdctl lists untagged images in its normal
/// listing (`<none>` repository). The Docker CLI from v29 hides them unless asked by filter
/// (`-a` would add every build layer), so a docker answer is topped up with one extra call.
///
/// The top-up does not depend on the first answer, so it runs beside it: two serial CLI calls
/// were ~380 ms of every fifteen-second refresh on a 27-image profile.
pub fn list_images() -> Result<Vec<Image>, String> {
    std::thread::scope(|scope| {
        let top_up = (client_label() == "docker").then(|| {
            scope.spawn(|| run_client(&["images", "--filter", "dangling=true", "--format", IMAGE_FORMAT]).0)
        });
        let (raw, _client) = run_client(&["images", "--format", IMAGE_FORMAT]);
        let mut images = parse_images(&raw?);
        if let Some(extra) = top_up.and_then(|handle| handle.join().ok()).and_then(|result| result.ok()) {
            merge_images(&mut images, parse_images(&extra));
        }
        Ok(images)
    })
}

#[derive(Deserialize, Serialize, Clone)]
pub struct ImagePlatform {
    pub id: String,
    pub architecture: String,
    /// Repo digest without the `repo@` prefix. Two tags that point at the same bits share it,
    /// and it is the only name that survives a retag. Falls back to the image id.
    pub digest: String,
}

/// An image id reaches `image inspect` as argv. The ids come from our own list, but the
/// command is callable from the webview, so only digest-shaped strings are forwarded: a
/// leading `-` would be read as a flag and anything else would inspect a name the UI never
/// showed. `docker images {{.ID}}` prints 12 lowercase hex characters; inspect answers the
/// full `sha256:` digest.
fn valid_image_id(id: &str) -> bool {
    let hex = id.strip_prefix("sha256:").unwrap_or(id);
    (12..=64).contains(&hex.len()) && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn parse_platforms(raw: &str) -> Vec<ImagePlatform> {
    let Ok(images) = serde_json::from_str::<Vec<serde_json::Value>>(raw) else { return Vec::new() };
    images
        .iter()
        .filter_map(|img| {
            let id = img["Id"].as_str().filter(|s| !s.is_empty())?;
            let architecture = img["Architecture"].as_str().unwrap_or_default();
            let digest = img["RepoDigests"]
                .as_array()
                .and_then(|a| a.iter().find_map(|d| d.as_str()))
                .map(|d| d.rsplit_once('@').map(|(_, hash)| hash.to_string()).unwrap_or_else(|| d.to_string()))
                .unwrap_or_else(|| id.to_string());
            (!architecture.is_empty()).then(|| ImagePlatform {
                id: id.to_string(),
                architecture: architecture.to_string(),
                digest,
            })
        })
        .collect()
}

/// Every key one row can be asked for by: the id `inspect` returns (`sha256:…`), the bare hex
/// the images list prints, and the twelve-character prefix the table joins on. The list, the
/// table and this command each name an image differently, and all three must hit.
fn platform_keys(row: &ImagePlatform) -> Vec<String> {
    let bare = row.id.strip_prefix("sha256:").unwrap_or(&row.id);
    let mut keys: Vec<String> = Vec::with_capacity(4);
    for key in [row.id.as_str(), bare] {
        if key.len() >= 12 {
            keys.push(key[..12].to_string());
        }
        keys.push(key.to_string());
    }
    keys.sort();
    keys.dedup();
    keys
}

/// An image id is a content digest, so a cached answer cannot become wrong: a rebuilt image has
/// a new id, and only a pruned id leaves dead weight behind. Process-lifetime on purpose — one
/// entry per image this window has ever shown, a few hundred bytes each.
static PLATFORM_CACHE: std::sync::LazyLock<RwLock<std::collections::HashMap<String, ImagePlatform>>> =
    std::sync::LazyLock::new(|| RwLock::new(std::collections::HashMap::new()));

/// The requested ids split into the rows the cache already answers and the ids it does not
/// hold, both in request order. Pure, so the diffing is testable without a daemon.
fn split_known(cache: &std::collections::HashMap<String, ImagePlatform>, ids: &[&str]) -> (Vec<ImagePlatform>, Vec<String>) {
    let mut answered = Vec::with_capacity(ids.len());
    let mut missing = Vec::new();
    for id in ids {
        match cache.get(*id) {
            Some(row) => answered.push(row.clone()),
            None => missing.push((*id).to_string()),
        }
    }
    (answered, missing)
}

/// Rows for the requested ids, matched through every key a row answers to and returned in the
/// caller's order. An id nothing answers for is simply absent: the table draws `—`, never an
/// invented architecture.
fn rows_for(rows: &[ImagePlatform], ids: &[&str]) -> Vec<ImagePlatform> {
    let mut index: std::collections::HashMap<String, &ImagePlatform> = std::collections::HashMap::new();
    for row in rows {
        for key in platform_keys(row) {
            index.insert(key, row);
        }
    }
    ids.iter().filter_map(|id| index.get(*id).map(|row| (*row).clone())).collect()
}

/// `docker image ls` prints no platform, so the Images table learns which rows are emulated
/// from one batched `image inspect`. The whole set was re-inspected whenever the ids changed;
/// the cache turns that into "inspect only what this window has never seen", so the second
/// call for the same set spawns nothing at all.
pub fn image_platforms(ids: &[String]) -> Result<Vec<ImagePlatform>, String> {
    let valid: Vec<&str> = ids.iter().map(String::as_str).filter(|id| valid_image_id(id)).collect();
    if valid.is_empty() { return Ok(Vec::new()); }
    let (answered, missing) = match PLATFORM_CACHE.read() {
        Ok(cache) => split_known(&cache, &valid),
        Err(_) => (Vec::new(), valid.iter().map(|id| (*id).to_string()).collect()),
    };
    if missing.is_empty() {
        return Ok(answered);
    }
    let mut args = vec!["image", "inspect"];
    args.extend(missing.iter().map(String::as_str));
    let (raw, _client) = run_client(&args);
    // A refused inspect caches nothing and answers the caller the same error it saw before,
    // so its next wave asks again and already-known rows are still there to merge.
    let fetched = parse_platforms(&raw?);
    if let Ok(mut cache) = PLATFORM_CACHE.write() {
        for row in &fetched {
            for key in platform_keys(row) {
                cache.insert(key, row.clone());
            }
        }
    }
    let mut all = answered;
    all.extend(fetched);
    Ok(rows_for(&all, &valid))
}

#[derive(Deserialize, Serialize, Clone)]
pub struct Volume {
    pub name: String,
    pub driver: String,
    pub mountpoint: String,
}

pub fn list_volumes() -> Result<Vec<Volume>, String> {
    let raw = run_docker(&[
        "volume", "ls", "--format", "{{.Name}}\t{{.Driver}}\t{{.Mountpoint}}",
    ])?;
    Ok(raw.lines().filter_map(|line| {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 3 { return None; }
        Some(Volume { name: f[0].into(), driver: f[1].into(), mountpoint: f[2].into() })
    }).collect())
}

pub fn container_logs(id: &str, tail: u32) -> Result<String, String> {
    run_docker(&["logs", "--timestamps", "--tail", &tail.to_string(), id])
}

pub fn container_action(id: &str, action: &str) -> Result<String, String> {
    let args: Vec<&str> = match action {
        "start" => vec!["start", id],
        "stop" => vec!["stop", id],
        "restart" => vec!["restart", id],
        "remove" => vec!["rm", "-f", id],
        _ => return Err(format!("unknown action: {action}")),
    };
    let out = run_docker_action(&args);
    if action == "remove" {
        invalidate_disk_usage();
    }
    out
}

pub fn inspect(id: &str) -> Result<String, String> { run_docker(&["inspect", id]) }

/// Docker refuses a memory limit under 6 MiB on Linux.
const MIN_MEMORY_LIMIT: u64 = 6 * 1024 * 1024;

fn update_memory_args(id: &str, bytes: u64) -> Result<Vec<String>, String> {
    if id.is_empty() || id.starts_with('-') {
        return Err("invalid container id".to_string());
    }
    // `docker update --memory 0` is accepted and then ignored: a limit cannot be removed from
    // an existing container, only from a new one.
    if bytes == 0 {
        return Err("Docker cannot remove a memory limit from a live container; recreate it without --memory".to_string());
    }
    if bytes < MIN_MEMORY_LIMIT {
        return Err(format!(
            "memory limit must be at least {} MiB",
            MIN_MEMORY_LIMIT / (1024 * 1024)
        ));
    }
    // Swap follows memory: raising the limit while a lower swap ceiling stays behind makes
    // the client reject the update, and 0 clears both ceilings together.
    Ok(vec![
        "update".to_string(),
        format!("--memory={bytes}"),
        format!("--memory-swap={bytes}"),
        id.to_string(),
    ])
}

/// Change a live container's cgroup memory limit without recreating it. Raising it is the
/// way out of an imminent OOM kill; setting one on an unlimited container confines the
/// damage to that container instead of the whole guest.
pub fn container_update_memory(id: &str, bytes: u64) -> Result<String, String> {
    let args = update_memory_args(id, bytes)?;
    let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
    run_docker_action(&borrowed)
}

/// A reference the Images page may pull. The same whitelist the model fields use: an image ref
/// needs letters, digits and `._/:-@+`, and a leading `-` would turn into a docker flag.
pub fn safe_image_ref(reference: &str) -> Result<(), String> {
    let ok = !reference.is_empty()
        && !reference.starts_with('-')
        && reference.len() <= 300
        && reference.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | ':' | '@' | '+' | '-'));
    if ok { Ok(()) } else { Err(format!("{reference:?} is not an image reference: use letters, digits, '.', '_', '/', ':', '@', '+', '-'")) }
}

/// `docker pull <ref>`. The Images page otherwise offered only removal, so a fresh profile had
/// nothing to look at and no way to get anything.
pub fn image_pull(reference: &str) -> Result<String, String> {
    safe_image_ref(reference)?;
    let out = run_docker_wait(&["pull", reference]);
    invalidate_disk_usage();
    out
}

pub fn image_remove(id: &str) -> Result<String, String> {
    let out = run_docker_action(&["rmi", "-f", id]);
    invalidate_disk_usage();
    out
}
pub fn volume_remove(name: &str) -> Result<String, String> {
    let out = run_docker_action(&["volume", "rm", "-f", name]);
    invalidate_disk_usage();
    out
}

/// The volume's `_data` directory inside the guest, straight from the client so it matches
/// the active runtime: Docker keeps volumes under `/var/lib/docker`, containerd elsewhere.
pub fn volume_mountpoint(name: &str) -> Result<String, String> {
    let raw = run_docker(&["volume", "inspect", "--format", "{{.Mountpoint}}", name])?;
    let path = raw.trim();
    if path.is_empty() {
        return Err(format!("volume {name} reports no mountpoint"));
    }
    Ok(path.to_string())
}
/// Removes a user-defined network. Docker rejects built-in networks (bridge/host/none)
/// and any network with attached containers, so the CLI error is surfaced verbatim.
pub fn network_remove(name: &str) -> Result<String, String> { run_docker_action(&["network", "rm", name]) }
#[derive(Deserialize, Serialize, Clone)]
pub struct Network { pub name: String, pub driver: String, pub scope: String }

pub fn list_networks() -> Result<Vec<Network>, String> {
    let raw = run_docker(&["network", "ls", "--format", "{{.Name}}\t{{.Driver}}\t{{.Scope}}"])?;
    Ok(raw.lines().filter_map(|line| {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 3 { return None; }
        Some(Network { name: f[0].into(), driver: f[1].into(), scope: f[2].into() })
    }).collect())
}

#[derive(serde::Deserialize, Clone)]
pub struct PruneOpts {
    pub containers: bool,
    pub networks: bool,
    pub images: bool,
    pub all_images: bool,
    pub volumes: bool,
    pub build_cache: bool,
}

/// The prune commands a dialog selection maps to, in the order they run. Each carries the
/// label the progress card shows, so the argv and the sentence a user reads are pinned by
/// the same column instead of drifting apart.
fn prune_jobs(o: &PruneOpts) -> Vec<(&'static str, Vec<&'static str>)> {
    let mut jobs: Vec<(&'static str, Vec<&'static str>)> = Vec::new();
    if o.containers { jobs.push(("Stopped containers", vec!["container", "prune", "-f"])); }
    if o.networks { jobs.push(("Unused networks", vec!["network", "prune", "-f"])); }
    if o.build_cache { jobs.push(("Build cache", vec!["builder", "prune", "-f"])); }
    // Docker 23+ prunes only *anonymous* volumes without `-a`; the dialog lists named ones,
    // so this flag is what makes the promise true.
    if o.volumes { jobs.push(("Unused volumes", vec!["volume", "prune", "-fa"])); }
    if o.all_images { jobs.push(("All unused images", vec!["image", "prune", "-af"])); }
    else if o.images { jobs.push(("Dangling images", vec!["image", "prune", "-f"])); }
    jobs
}

/// One progress line for the prune card. A step is reported twice — `running`, then `ok` or
/// `failed` — because a prune CLI gives no interim output, so the card names what is being
/// pruned now instead of inventing a percentage inside a step.
#[derive(Serialize, Clone, Default)]
pub struct PruneEvent {
    /// `start`, `step`, or `done`.
    pub kind: &'static str,
    /// 1-based step being reported; 0 on `start` and `done`.
    pub index: usize,
    pub total: usize,
    pub label: &'static str,
    /// `running`, `ok`, `failed`, or empty.
    pub state: &'static str,
    /// The step's own CLI output, capped: Docker prints the reclaimed total last.
    pub output: String,
    pub error: String,
}

const PRUNE_OUTPUT_CAP: usize = 2000;

fn capped_output(s: &str) -> String {
    if s.len() <= PRUNE_OUTPUT_CAP { return s.to_string(); }
    let mut start = s.len() - PRUNE_OUTPUT_CAP;
    while start < s.len() && !s.is_char_boundary(start) { start += 1; }
    format!("…{}", &s[start..])
}

/// The client and endpoint one prune run keeps for all its jobs. Both are process-wide, so a
/// profile switch mid-run would otherwise send the remaining jobs to a different daemon —
/// pruning profile B after the user asked to prune profile A.
struct ClientPin {
    client: Client,
    endpoint: Option<String>,
}

impl ClientPin {
    fn capture() -> Self {
        ClientPin {
            client: CLIENT.read().map(|c| c.clone()).unwrap_or(Client::Docker),
            endpoint: ENDPOINT.read().ok().and_then(|slot| slot.clone()),
        }
    }

    /// A prune child: no deadline, and pinned arguments, never the globals it was built from.
    fn run(&self, args: &[&str]) -> Result<String, String> {
        let mut cmd = match &self.client {
            Client::Docker => {
                let mut c = Command::new("docker");
                c.args(args);
                if let Some(host) = &self.endpoint { c.env("DOCKER_HOST", host); }
                c
            }
            Client::ColimaNerdctl(profile) => {
                let mut c = Command::new("colima");
                c.args(nerdctl_argv(profile, args));
                c
            }
        };
        run_output(&mut cmd, crate::proc::NO_LIMIT)
    }
}

/// Runs the selected prune jobs in sequence, reporting each step. A failing job does not stop
/// the rest, as before; the combined output is returned once every job has run.
pub fn prune_stream(o: &PruneOpts, on_event: impl Fn(&PruneEvent) -> bool) -> Result<String, String> {
    let jobs = prune_jobs(o);
    let total = jobs.len();
    let pin = ClientPin::capture();
    let _ = on_event(&PruneEvent { kind: "start", total, ..Default::default() });
    let mut out = String::new();
    let mut errors = Vec::new();
    for (i, (label, args)) in jobs.iter().enumerate() {
        let index = i + 1;
        let _ = on_event(&PruneEvent { kind: "step", index, total, label, state: "running", ..Default::default() });
        match pin.run(args) {
            Ok(s) => {
                out.push_str(&s);
                let _ = on_event(&PruneEvent { kind: "step", index, total, label, state: "ok", output: capped_output(&s), ..Default::default() });
            }
            Err(e) => {
                errors.push(e.clone());
                let _ = on_event(&PruneEvent { kind: "step", index, total, label, state: "failed", error: capped_output(&e), ..Default::default() });
            }
        }
    }
    if out.trim().is_empty() && !errors.is_empty() {
        let error = errors.join("\n");
        let _ = on_event(&PruneEvent { kind: "done", total, state: "failed", error: capped_output(&error), ..Default::default() });
        return Err(error);
    }
    invalidate_disk_usage();
    if !errors.is_empty() { out.push_str("\nWarnings:\n"); out.push_str(&errors.join("\n")); }
    let _ = on_event(&PruneEvent {
        kind: "done",
        total,
        state: if errors.is_empty() { "ok" } else { "failed" },
        output: capped_output(&out),
        error: capped_output(&errors.join("\n")),
        ..Default::default()
    });
    Ok(out)
}

#[derive(Serialize, Clone, Default)]
pub struct DiskUsage {
    pub images: u64,
    pub containers: u64,
    pub volumes: u64,
    pub build_cache: u64,
    pub reclaimable: u64,
}

/// `docker system df` walks the VM's disk and costs ~1.3 s on a real profile, so it is
/// the most expensive call a refresh makes. Sizes only move on pull/build/prune; a
/// reading is reused for a minute and cleared by the operations that change it.
const DISK_TTL: Duration = Duration::from_secs(60);
static DISK_CACHE: RwLock<Option<(Instant, DiskUsage)>> = RwLock::new(None);

/// Counts cache invalidations. A verbose scan that started before one describes a store (or
/// a profile) that has since changed, so its parsed rows must not seed the fresh cache.
static INVALIDATIONS: AtomicU64 = AtomicU64::new(0);

fn invalidate_disk_usage() {
    INVALIDATIONS.fetch_add(1, Ordering::SeqCst);
    if let Ok(mut slot) = DISK_CACHE.write() {
        *slot = None;
    }
    if let Ok(mut slot) = VOLUME_SIZES_CACHE.write() {
        *slot = None;
    }
}

#[derive(Serialize, Clone)]
pub struct VolumeSize {
    pub name: String,
    pub size: u64,
}

/// Per-volume sizes come from the same `system df -v` walk as the disk totals, so they
/// share its one-minute cache instead of paying for the scan on every Volumes visit.
static VOLUME_SIZES_CACHE: RwLock<Option<(Instant, Vec<VolumeSize>)>> = RwLock::new(None);

/// Largest first, then by name: the one order every producer of this cache answers in, so
/// the Volumes page cannot tell whether the CLI or a seeded scan wrote the rows.
fn sort_volume_sizes(rows: &mut [VolumeSize]) {
    rows.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.name.cmp(&b.name)));
}

/// One row of either `system df -v` shape. The name is the key the page joins on, so a row
/// without one is not a volume; a client that omits `Size` sizes it at 0 instead of losing
/// the row.
fn volume_size_row(v: &serde_json::Value) -> Option<VolumeSize> {
    let name = v["Name"].as_str().filter(|n| !n.is_empty())?.to_string();
    Some(VolumeSize { name, size: v["Size"].as_str().map(parse_size).unwrap_or(0) })
}

/// Volume rows from one full `system df -v` body (`{"Images":[…],"Volumes":[…],…}`), the
/// shape Cleanup already holds. `None` when the body is not JSON or carries no `Volumes`
/// array: a scan this app cannot read must seed nothing. A valid body with an empty array
/// is `Some(vec![])`, which is a real "this profile has no volumes" answer.
pub(crate) fn parse_volume_sizes(raw: &str) -> Option<Vec<VolumeSize>> {
    let doc: serde_json::Value = serde_json::from_str(raw.trim()).ok()?;
    let rows = doc.get("Volumes")?.as_array()?;
    Some(rows.iter().filter_map(volume_size_row).collect())
}

/// The state a scan must be judged against: read it before starting, pass it to
/// [`seed_volume_sizes`]. Any prune, remove or profile switch between the two bumps it.
pub(crate) fn invalidation_mark() -> u64 {
    INVALIDATIONS.load(Ordering::SeqCst)
}

/// Hands the rows of a verbose scan the caller already parsed to the size cache, so the
/// Volumes page and Sherlock's group page are answered without a second walk of the same
/// store. Callers seed only after a successful parse, so a failed scan can never pin
/// zeros; `mark` is the [`invalidation_mark`] taken when that scan started, and rows from
/// before a prune, remove or profile switch are dropped instead of seeding a cache that
/// has since moved on. `pub(crate)` plus a bool so the drop is visible to a test.
pub(crate) fn seed_volume_sizes(rows: Vec<VolumeSize>, mark: u64) -> bool {
    let mut fresh = rows;
    sort_volume_sizes(&mut fresh);
    if INVALIDATIONS.load(Ordering::SeqCst) != mark {
        return false;
    }
    match VOLUME_SIZES_CACHE.write() {
        Ok(mut slot) => {
            // Re-check inside the write: an invalidation that landed while this thread
            // waited for the lock clears the slot it competes with, and must win.
            if INVALIDATIONS.load(Ordering::SeqCst) != mark {
                return false;
            }
            *slot = Some((Instant::now(), fresh));
            true
        }
        Err(_) => false,
    }
}

fn read_volume_sizes() -> Option<Vec<VolumeSize>> {
    let raw = run_docker(&["system", "df", "-v", "--format", "{{json .Volumes}}"]).ok()?;
    let rows: Vec<serde_json::Value> = serde_json::from_str(raw.trim()).ok()?;
    Some(rows.iter().filter_map(volume_size_row).collect())
}

/// Every volume the client can size, largest first. Empty when the client cannot report.
pub fn volume_sizes() -> Vec<VolumeSize> {
    if let Ok(slot) = VOLUME_SIZES_CACHE.read() {
        if let Some((at, cached)) = slot.as_ref() {
            if at.elapsed() < DISK_TTL {
                return cached.clone();
            }
        }
    }
    let Some(mut fresh) = read_volume_sizes() else {
        return Vec::new();
    };
    sort_volume_sizes(&mut fresh);
    if let Ok(mut slot) = VOLUME_SIZES_CACHE.write() {
        *slot = Some((Instant::now(), fresh.clone()));
    }
    fresh
}

pub(crate) fn parse_size(s: &str) -> u64 {
    let s = s.split(" (").next().unwrap_or(s).trim();
    let idx = s.find(|c: char| c.is_alphabetic()).unwrap_or(s.len());
    let (num, unit) = s.split_at(idx);
    let n: f64 = num.trim().parse().unwrap_or(0.0);
    let mult = match unit.trim() {
        "B" => 1.0,
        "kB" | "KB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        _ => 1.0,
    };
    (n * mult) as u64
}

pub fn disk_usage() -> DiskUsage {
    if let Ok(slot) = DISK_CACHE.read() {
        if let Some((at, cached)) = slot.as_ref() {
            if at.elapsed() < DISK_TTL {
                return cached.clone();
            }
        }
    }
    // A failed read (daemon stopped, nerdctl without `system df`) must not be cached:
    // that would pin zeros for the whole TTL after one transient error.
    let Some(fresh) = read_disk_usage() else {
        return DiskUsage::default();
    };
    if let Ok(mut slot) = DISK_CACHE.write() {
        *slot = Some((Instant::now(), fresh.clone()));
    }
    fresh
}

fn read_disk_usage() -> Option<DiskUsage> {
    #[derive(Deserialize)]
    struct Row { #[serde(rename = "Type")] kind: String, #[serde(rename = "Size")] size: String, #[serde(rename = "Reclaimable")] reclaimable: String }
    let raw = run_docker(&["system", "df", "--format", "{{json .}}"]).ok()?;
    let mut d = DiskUsage::default();
    let mut parsed_any = false;
    for line in raw.lines() {
        let Ok(r) = serde_json::from_str::<Row>(line.trim()) else {
            continue;
        };
        parsed_any = true;
        let v = parse_size(&r.size);
        match r.kind.as_str() {
            "Images" => d.images = v,
            "Containers" => d.containers = v,
            "Local Volumes" => d.volumes = v,
            "Build Cache" => d.build_cache = v,
            _ => {}
        }
        d.reclaimable += parse_size(&r.reclaimable);
    }
    parsed_any.then_some(d)
}

#[derive(Serialize, Clone)]
pub struct ContainerStat {
    pub id: String,
    pub name: String,
    /// Percent of one CPU; Docker reports >100 for multi-core containers.
    pub cpu: f64,
    pub mem: u64,
    pub mem_limit: u64,
    pub mem_pct: f64,
    pub pids: u32,
    pub net_rx: u64,
    pub net_tx: u64,
    pub block_read: u64,
    pub block_write: u64,
}

#[derive(Deserialize)]
struct RawStat {
    #[serde(rename = "ID")] id: String,
    #[serde(rename = "Name")] name: String,
    #[serde(rename = "CPUPerc")] cpu: String,
    #[serde(rename = "MemPerc")] mem_pct: String,
    #[serde(rename = "MemUsage")] mem_usage: String,
    #[serde(rename = "PIDs")] pids: String,
    #[serde(rename = "NetIO")] net_io: String,
    #[serde(rename = "BlockIO")] block_io: String,
}

fn percent(s: &str) -> f64 {
    s.trim().trim_end_matches('%').parse::<f64>().unwrap_or(0.0)
}

/// "202.3MiB" / "1.5GiB" / "0B" → bytes.
fn human_bytes(s: &str) -> u64 {
    let s = s.trim();
    let split = s.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: f64 = num.parse().unwrap_or(0.0);
    let mult = match unit.trim().to_ascii_lowercase().as_str() {
        "b" => 1.0,
        "kib" | "kb" => 1024.0,
        "mib" | "mb" => 1024.0 * 1024.0,
        "gib" | "gb" => 1024.0 * 1024.0 * 1024.0,
        "tib" | "tb" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => 1.0,
    };
    (n * mult) as u64
}

/// `docker stats` redraws in place even when its stdout is a pipe: every sample arrives
/// wrapped in cursor controls (`ESC [ J`, `ESC [ H`). JSON cannot start with those.
pub fn strip_ansi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        // A CSI sequence is ESC `[`, parameter bytes, then one final byte 0x40..=0x7e.
        if chars.next() != Some('[') {
            continue;
        }
        for c in chars.by_ref() {
            if ('@'..='~').contains(&c) {
                break;
            }
        }
    }
    out
}

pub(crate) fn parse_stat_line(line: &str) -> Option<ContainerStat> {
    let t = line.trim();
    if t.is_empty() {
        return None;
    }
    let s: RawStat = serde_json::from_str(t).ok()?;
    let mut parts = s.mem_usage.split('/');
    let mem = human_bytes(parts.next().unwrap_or("0"));
    let mem_limit = human_bytes(parts.next().unwrap_or("0"));
    let mut net = s.net_io.split('/');
    let net_rx = human_bytes(net.next().unwrap_or("0"));
    let net_tx = human_bytes(net.next().unwrap_or("0"));
    let mut block = s.block_io.split('/');
    let block_read = human_bytes(block.next().unwrap_or("0"));
    let block_write = human_bytes(block.next().unwrap_or("0"));
    Some(ContainerStat {
        id: s.id,
        name: s.name,
        cpu: percent(&s.cpu),
        mem,
        mem_limit,
        mem_pct: percent(&s.mem_pct),
        pids: s.pids.trim().parse().unwrap_or(0),
        net_rx,
        net_tx,
        block_read,
        block_write,
    })
}

pub fn container_stats() -> Result<Vec<ContainerStat>, String> {
    let raw = run_docker(&["stats", "--no-stream", "--format", "{{json .}}"])?;
    Ok(raw.lines().filter_map(parse_stat_line).collect())
}

/// One `stats --no-stream` round trip for the investigator's live panel.
pub fn container_stats_one(id: &str) -> Result<ContainerStat, String> {
    let raw = run_docker(&["stats", "--no-stream", "--format", "{{json .}}", id])?;
    raw.lines()
        .find_map(parse_stat_line)
        .ok_or_else(|| format!("no live stats reported for {id}"))
}

/// Docker's streaming `stats` redraws at 2 Hz but only produces a fresh reading once a
/// second; forward one sample per second so chart points and network deltas stay honest.
const STATS_MIN_GAP: Duration = Duration::from_millis(700);

/// Reads a streaming `docker stats` child's stdout until EOF or until `emit` returns false.
/// Lines are ANSI-stripped before parsing because the CLI keeps its redraw controls even
/// through a pipe. Returns false when the caller stopped early.
pub fn read_stats_lines<R: std::io::BufRead>(reader: R, mut emit: impl FnMut(ContainerStat) -> bool) -> bool {
    let mut last = Instant::now() - STATS_MIN_GAP;
    for raw in reader.lines().map_while(Result::ok) {
        let Some(stat) = parse_stat_line(&strip_ansi(&raw)) else { continue };
        if last.elapsed() < STATS_MIN_GAP { continue; }
        last = Instant::now();
        if !emit(stat) { return false; }
    }
    true
}

/// The same reader for a stream that carries every container: the redraw throttle has to be
/// per container, or a four-container stream would keep only the first line of each second.
/// A container that stopped is forgotten after half a minute so the map stays small.
pub fn read_stats_lines_all<R: std::io::BufRead>(reader: R, mut emit: impl FnMut(ContainerStat) -> bool) -> bool {
    let mut last: std::collections::HashMap<String, Instant> = std::collections::HashMap::new();
    for raw in reader.lines().map_while(Result::ok) {
        let Some(stat) = parse_stat_line(&strip_ansi(&raw)) else { continue };
        let now = Instant::now();
        match last.get(&stat.id) {
            Some(at) if now.duration_since(*at) < STATS_MIN_GAP => continue,
            _ => {}
        }
        last.insert(stat.id.clone(), now);
        last.retain(|_, at| now.duration_since(*at) < Duration::from_secs(30));
        if !emit(stat) { return false; }
    }
    true
}

#[derive(Serialize, Clone)]
pub struct NetworkContainer {
    pub name: String,
    pub ip: String,
    pub mac: String,
}

#[derive(Serialize, Clone)]
pub struct NetworkMapEntry {
    pub id: String,
    pub name: String,
    pub driver: String,
    pub scope: String,
    pub internal: bool,
    pub subnet: String,
    pub gateway: String,
    pub containers: Vec<NetworkContainer>,
}

pub fn network_map() -> Result<Vec<NetworkMapEntry>, String> {
    let ids = run_docker(&["network", "ls", "-q"])?;
    let ids: Vec<&str> = ids.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec!["network", "inspect"];
    args.extend(ids);
    let raw = run_docker(&args)?;
    let parsed: Vec<serde_json::Value> =
        serde_json::from_str(&raw).map_err(|e| format!("parse networks: {e}"))?;
    let mut out = Vec::new();
    for net in parsed {
        let name = net["Name"].as_str().unwrap_or_default().to_string();
        let mut containers = Vec::new();
        if let Some(map) = net["Containers"].as_object() {
            for (_, c) in map {
                containers.push(NetworkContainer {
                    name: c["Name"].as_str().unwrap_or_default().to_string(),
                    ip: c["IPv4Address"].as_str().unwrap_or_default().to_string(),
                    mac: c["MacAddress"].as_str().unwrap_or_default().to_string(),
                });
            }
        }
        containers.sort_by(|a, b| a.name.cmp(&b.name));
        let ipam = net["IPAM"]["Config"].as_array().and_then(|a| a.first());
        out.push(NetworkMapEntry {
            id: net["Id"].as_str().unwrap_or_default().chars().take(12).collect(),
            name,
            driver: net["Driver"].as_str().unwrap_or_default().to_string(),
            scope: net["Scope"].as_str().unwrap_or_default().to_string(),
            internal: net["Internal"].as_bool().unwrap_or(false),
            subnet: ipam.and_then(|c| c["Subnet"].as_str()).unwrap_or_default().to_string(),
            gateway: ipam.and_then(|c| c["Gateway"].as_str()).unwrap_or_default().to_string(),
            containers,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    /// Pull is the only way to get an image into a fresh profile; the ref is user input.
    #[test]
    fn image_refs_reject_flags_and_spaces() {
        for ok in ["nginx:1", "ghcr.io/org/app:1.2.3", "sha256:abc123", "registry:5000/a/b@sha256:deadbeef"] {
            assert!(super::safe_image_ref(ok).is_ok(), "{ok}");
        }
        for bad in ["", "-f", "nginx latest", "a;b", "a$(id)", "a`id`"] {
            assert!(super::safe_image_ref(bad).is_err(), "{bad:?}");
        }
    }

    /// `image inspect` answers one object per id; a row without `Architecture` is not worth a
    /// placeholder because the caller already renders `—` for an unknown platform.
    #[test]
    fn image_platforms_parse_the_inspect_array() {
        let raw = r#"[
            {"Id":"sha256:aaaaaaaaaaaaaaaa","Architecture":"amd64","Os":"linux",
             "RepoDigests":["nginx@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"]},
            {"Id":"sha256:bbbbbbbbbbbbbbbb","Architecture":"arm64","RepoDigests":[]},
            {"Id":"sha256:cccccccccccccccc"}
        ]"#;
        let parsed = super::parse_platforms(raw);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id, "sha256:aaaaaaaaaaaaaaaa");
        assert_eq!(parsed[0].architecture, "amd64");
        assert_eq!(parsed[0].digest, "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef");
        assert_eq!(parsed[1].architecture, "arm64");
        // An image that was never pushed has no repo digest; the id is the only stable name.
        assert_eq!(parsed[1].digest, "sha256:bbbbbbbbbbbbbbbb");
        assert!(super::parse_platforms("not json").is_empty());
    }

    /// The Images table, the image list and `inspect` each name an image differently: the
    /// `sha256:` id inspect returns, the bare hex `docker images` prints, and the twelve-
    /// character prefix the table joins on. A cached row must answer all three, in the order
    /// the caller asked, and an id nothing knows must stay absent (the column draws `—`).
    #[test]
    fn a_cached_platform_answers_every_name_the_table_uses() {
        let long = ImagePlatform { id: format!("sha256:{}", "ab".repeat(32)), architecture: "amd64".into(), digest: "sha256:cd".into() };
        let short = ImagePlatform { id: format!("sha256:{}", "ef".repeat(32)), architecture: "arm64".into(), digest: "sha256:01".into() };
        let bare = long.id["sha256:".len()..].to_string();
        let prefix = short.id["sha256:".len()..][..12].to_string();
        let rows = vec![long.clone(), short.clone()];

        // Asked by full id, bare hex and 12-char prefix — and in the caller's order.
        let ids = [long.id.as_str(), bare.as_str(), prefix.as_str()];
        let answered = super::rows_for(&rows, &ids);
        assert_eq!(answered.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), [long.id.as_str(), long.id.as_str(), short.id.as_str()]);
        assert_eq!(answered[2].architecture, "arm64");
        // A pruned or unknown id is absent, never an invented architecture.
        assert!(super::rows_for(&rows, &["ffffffffffff"]).is_empty());
    }

    /// Only unknown ids reach the CLI: the second call for a set the cache already holds asks
    /// for nothing, which is what turns 793 ms of `image inspect` into no spawn at all.
    #[test]
    fn split_known_answers_hits_and_lists_only_misses() {
        let known = ImagePlatform { id: format!("sha256:{}", "10".repeat(32)), architecture: "arm64".into(), digest: "sha256:11".into() };
        let mut cache = std::collections::HashMap::new();
        for key in super::platform_keys(&known) {
            cache.insert(key, known.clone());
        }
        let prefix = &known.id["sha256:".len()..][..12];
        let unknown = "ffffffffffff";
        let ids = [prefix, unknown];
        let (answered, missing) = super::split_known(&cache, &ids);
        assert_eq!(answered.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), [known.id.as_str()]);
        assert_eq!(missing, vec![unknown.to_string()]);
        // Nothing known: every id is a miss, in request order.
        let (none, all) = super::split_known(&std::collections::HashMap::new(), &ids);
        assert!(none.is_empty());
        assert_eq!(all, vec![prefix.to_string(), unknown.to_string()]);
    }

    /// The project page's health table reads these three fields straight off inspect: the exit
    /// status of the last run, whether the kernel killed it, and the service name Compose
    /// stamped. A missing mapping shows up as a row that says "up" for a dead container.
    #[test]
    fn container_detail_maps_exit_oom_and_compose_labels() {
        let raw = serde_json::json!({
            "Id": "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
            "Name": "/shopstack-api-1",
            "Created": "2026-11-18T20:00:00Z",
            "State": {"Status": "exited", "ExitCode": 137, "OOMKilled": true, "Pid": 0,
                      "StartedAt": "2026-11-18T20:00:00Z", "FinishedAt": "2026-11-18T20:05:00Z"},
            "RestartCount": 14,
            "HostConfig": {"RestartPolicy": {"Name": "on-failure", "MaximumRetryCount": 0},
                           "Memory": 536870912, "NanoCpus": 0},
            "Config": {"Image": "ghcr.io/acme/api:2.4.1",
                       "Labels": {"com.docker.compose.service": "api",
                                  "com.docker.compose.project.config_files": "/srv/shopstack/compose.yaml"},
                       "Healthcheck": {"Test": ["CMD-SHELL", "curl -f localhost || exit 1"]}},
        });
        let d = super::parse_container_detail(&raw);
        assert_eq!(d.exit_code, 137);
        assert!(d.oom_killed);
        assert_eq!(d.restart_count, 14);
        assert_eq!(d.restart_policy, "on-failure");
        assert_eq!(d.name, "shopstack-api-1");
        assert_eq!(
            d.labels.iter().find(|(k, _)| k == "com.docker.compose.service").map(|(_, v)| v.as_str()),
            Some("api")
        );
    }

    /// These strings become argv; a flag or a name must never reach the CLI.
    #[test]
    fn image_ids_are_digests_not_flags() {
        assert!(super::valid_image_id("0123456789ab"));
        assert!(super::valid_image_id(&format!("sha256:{}", "a".repeat(64))));
        for bad in ["--force", "", "nginx:1", "sha256:zzzzzzzzzzzz", "0123456789AB", "0123456789a"] {
            assert!(!super::valid_image_id(bad), "{bad:?}");
        }
    }

    /// The prune dialog lists named volumes; `volume prune` without `-a` only removes anonymous
    /// ones, so the job argv is pinned here.
    #[test]
    fn volume_prune_covers_named_volumes() {
        let jobs = super::prune_jobs(&super::PruneOpts { containers: false, networks: false, images: false, all_images: false, volumes: true, build_cache: false });
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].0, "Unused volumes");
        assert_eq!(jobs[0].1, vec!["volume", "prune", "-fa"]);
        let all = super::prune_jobs(&super::PruneOpts { containers: true, networks: true, images: false, all_images: true, volumes: true, build_cache: true });
        assert!(all.iter().any(|(label, argv)| label == &"All unused images" && argv.as_slice() == ["image", "prune", "-af"]));
        assert!(!all.iter().any(|(_, argv)| argv.as_slice() == ["image", "prune", "-f"]));
    }

    /// Every step gets a label: an unnamed step would make the progress card say "Pruning…"
    /// with no noun for a stage that can run for a minute.
    #[test]
    fn every_prune_step_is_named() {
        let all = super::prune_jobs(&super::PruneOpts { containers: true, networks: true, images: true, all_images: true, volumes: true, build_cache: true });
        assert_eq!(all.len(), 5);
        assert!(all.iter().all(|(label, argv)| !label.is_empty() && !argv.is_empty()));
        // The image variants are exclusive: `-af` already covers the dangling ids.
        assert_eq!(all.iter().filter(|(_, argv)| argv[0] == "image").count(), 1);
    }

    #[test]
    fn prune_output_keeps_the_tail() {
        let long = format!("line\n{}", "x".repeat(super::PRUNE_OUTPUT_CAP));
        let capped = super::capped_output(&long);
        assert!(capped.len() <= super::PRUNE_OUTPUT_CAP + 4);
        assert!(capped.starts_with('…'));
        assert_eq!(super::capped_output("short"), "short");
    }

    use super::{
        adopted_socket, disk_usage, human_bytes, invalidation_mark, parse_volume_sizes, percent,
        seed_volume_sizes, set_endpoint, volume_sizes, DiskUsage, ImagePlatform, VolumeSize,
        DISK_CACHE, VOLUME_SIZES_CACHE,
    };
    use std::sync::Mutex;
    use std::time::Instant;

    /// `set_endpoint` writes the process-wide endpoint and clears both caches, so the tests
    /// that seed either of them take this lock: one test's profile switch must not empty the
    /// cache another is reading.
    static CACHE_LOCK: Mutex<()> = Mutex::new(());

    /// The launch sets the socket from colima's convention and asks `colima status` to
    /// confirm it behind the caller. That late answer belongs to the profile it was started
    /// for: a switch that landed first must not be undone by it, and an empty socket (a
    /// stopped profile) must not replace a working one.
    #[test]
    fn late_status_only_confirms_the_active_profile() {
        assert_eq!(adopted_socket("alpha", "beta", "unix:///beta.sock", Some("unix:///alpha.sock")), None);
        assert_eq!(adopted_socket("alpha", "alpha", "unix:///elsewhere.sock", Some("unix:///alpha.sock")), Some("unix:///elsewhere.sock"));
        assert_eq!(adopted_socket("alpha", "alpha", "unix:///alpha.sock", Some("unix:///alpha.sock")), None);
        assert_eq!(adopted_socket("alpha", "alpha", "  ", Some("unix:///alpha.sock")), None);
    }

    /// The `docker system df` reading must be served from cache: a refresh that paid
    /// 1.3 s for it every 15 s was the slowest part of the app.
    #[test]
    fn disk_usage_is_cached_until_invalidated() {
        let _guard = CACHE_LOCK.lock().expect("cache test lock");
        let seeded = DiskUsage { images: 42, containers: 7, volumes: 3, build_cache: 1, reclaimable: 9 };
        *DISK_CACHE.write().expect("cache lock") = Some((Instant::now(), seeded));
        assert_eq!(disk_usage().images, 42);
        set_endpoint(Some("unix:///nonexistent.sock".into()));
        assert!(DISK_CACHE.read().expect("cache lock").is_none());
    }

    /// Cleanup's `system df -v` body is the same scan that sizes the Volumes page, so its
    /// volume rows are the ones the cache must learn from. A body this app cannot read
    /// answers nothing (never an empty list, which would pin "no volumes" for a minute).
    #[test]
    fn volume_sizes_come_out_of_a_verbose_body() {
        const BODY: &str = r#"{"Images":[{"ID":"sha256:aaa","Size":"986MB"}],
"Containers":[{"ID":"abc","Size":"1.2MB"}],
"Volumes":[
{"Driver":"local","Links":"0","Mountpoint":"/var/lib/docker/volumes/old/_data","Name":"old","Size":"71.96MB"},
{"Driver":"local","Links":"1","Mountpoint":"/var/lib/docker/volumes/data/_data","Name":"data","Size":"2MB"}],
"BuildCache":[]}"#;
        let rows = parse_volume_sizes(BODY).expect("a verbose body carries its volumes");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows.iter().find(|v| v.name == "old").map(|v| v.size), Some(71_960_000));
        assert_eq!(rows.iter().find(|v| v.name == "data").map(|v| v.size), Some(2_000_000));

        // An empty array is a real answer; a body without one is not an answer at all.
        assert_eq!(parse_volume_sizes(r#"{"Images":[],"Volumes":[],"BuildCache":[]}"#).map(|v| v.len()), Some(0));
        assert!(parse_volume_sizes(r#"{"Images":[]}"#).is_none());
        assert!(parse_volume_sizes("docker: command not found").is_none());
        assert!(parse_volume_sizes("").is_none());
    }

    /// A seeded scan answers the next read without spawning a client: the endpoint points at
    /// a socket that does not exist, so any CLI call would answer empty instead of these rows.
    #[test]
    fn seeded_volume_sizes_are_served_without_a_client() {
        let _guard = CACHE_LOCK.lock().expect("cache test lock");
        set_endpoint(Some("unix:///nonexistent.sock".into()));
        let mark = invalidation_mark();
        assert!(seed_volume_sizes(
            vec![
                VolumeSize { name: "small".into(), size: 1 },
                VolumeSize { name: "large".into(), size: 9_000 },
                VolumeSize { name: "large-too".into(), size: 9_000 },
            ],
            mark,
        ));
        let rows = volume_sizes();
        let names: Vec<&str> = rows.iter().map(|v| v.name.as_str()).collect();
        // Largest first, then by name — the order the CLI path sorts into.
        assert_eq!(names, ["large", "large-too", "small"]);
        // The same contract the disk reading has: a profile switch (endpoint change) and a
        // prune both drop the cached sizes.
        set_endpoint(Some("unix:///elsewhere.sock".into()));
        assert!(VOLUME_SIZES_CACHE.read().expect("cache lock").is_none());
    }

    /// A scan that started before a switch must not seed the profile it did not scan: the
    /// real case is a Cleanup scan in flight while the user switches profile.
    #[test]
    fn a_scan_from_before_an_invalidation_does_not_seed() {
        let _guard = CACHE_LOCK.lock().expect("cache test lock");
        set_endpoint(Some("unix:///first.sock".into()));
        let stale = invalidation_mark();
        set_endpoint(Some("unix:///second.sock".into()));
        assert!(!seed_volume_sizes(vec![VolumeSize { name: "old".into(), size: 7 }], stale));
        assert!(VOLUME_SIZES_CACHE.read().expect("cache lock").is_none());
    }

    /// An empty volume list is a reading, not a miss: seeding it must still answer from
    /// cache rather than falling through to a client.
    #[test]
    fn an_empty_seed_is_a_cached_answer() {
        let _guard = CACHE_LOCK.lock().expect("cache test lock");
        set_endpoint(Some("unix:///nonexistent.sock".into()));
        assert!(seed_volume_sizes(Vec::new(), invalidation_mark()));
        assert!(volume_sizes().is_empty());
        let cached = VOLUME_SIZES_CACHE.read().expect("cache lock");
        assert!(matches!(cached.as_ref(), Some((_, rows)) if rows.is_empty()));
    }

    /// Untagged rows are new information, a tagged row already in the base list is not.
    #[test]
    fn merges_untagged_images_without_duplicates() {
        let mut images = super::parse_images("abc\tnginx\tlatest\t10MB\t2 days ago\n");
        super::merge_images(
            &mut images,
            super::parse_images("abc\tnginx\tlatest\t10MB\t2 days ago\ndef\t<none>\t<none>\t5MB\t1 hour ago\n"),
        );
        assert_eq!(images.len(), 2);
        assert!(images.iter().any(|i| i.id == "def" && i.repository == "<none>" && i.tag == "<none>"));
    }

    #[test]
    fn parses_human_sizes() {
        assert_eq!(human_bytes("0B"), 0);
        assert_eq!(human_bytes("512KiB"), 524288);
        assert_eq!(human_bytes("202.3MiB"), 212126924);
        assert_eq!(human_bytes("1.5GiB"), 1610612736);
        assert_eq!(human_bytes("2GB"), 2147483648);
    }

    #[test]
    fn parses_percentages() {
        assert_eq!(percent("5.30%"), 5.3);
        assert_eq!(percent("0.00%"), 0.0);
        assert_eq!(percent("garbage"), 0.0);
    }

    /// Both ceilings move together, and a value the client would reject never becomes argv.
    #[test]
    fn memory_update_sets_both_ceilings() {
        assert_eq!(
            super::update_memory_args("abc", 2 * 1024 * 1024 * 1024).unwrap(),
            vec!["update", "--memory=2147483648", "--memory-swap=2147483648", "abc"]
        );
        // Docker accepts `--memory 0` and ignores it, so removal is an error here instead.
        assert!(super::update_memory_args("abc", 0).is_err());
        assert!(super::update_memory_args("abc", 1024 * 1024).is_err());
        assert!(super::update_memory_args("--force", 1024 * 1024).is_err());
        assert!(super::update_memory_args("", 1024 * 1024).is_err());
    }
}

#[derive(Serialize, Clone)]
pub struct ContainerMount {
    pub source: String,
    pub destination: String,
    pub mode: String,
    pub kind: String,
}

#[derive(Serialize, Clone)]
pub struct ContainerNet {
    pub name: String,
    pub ip: String,
    pub ipv6: String,
    pub mac: String,
    pub gateway: String,
}

/// One published or merely exposed port of a container.
#[derive(Serialize, Clone)]
pub struct ContainerPort {
    /// Port as declared by the image, e.g. `5900`.
    pub container: String,
    pub proto: String,
    pub host_ip: String,
    /// Empty for ports the image exposes without publishing.
    pub host_port: String,
}

/// One entry of the container health check log.
#[derive(Serialize, Clone)]
pub struct HealthProbe {
    pub start: String,
    pub exit_code: i64,
    pub output: String,
}

#[derive(Serialize, Clone)]
pub struct ContainerDetail {
    pub id: String,
    pub name: String,
    pub image: String,
    pub image_id: String,
    pub command: String,
    pub created: String,
    pub started_at: String,
    pub finished_at: String,
    pub state: String,
    pub health: String,
    pub restart_policy: String,
    pub restart_count: u64,
    pub restart_max: u64,
    pub mounts: Vec<ContainerMount>,
    pub networks: Vec<ContainerNet>,
    pub env_count: usize,
    pub env: Vec<(String, String)>,
    pub labels: Vec<(String, String)>,
    pub ports: Vec<ContainerPort>,
    pub hostname: String,
    pub workdir: String,
    pub user: String,
    pub entrypoint: String,
    pub cmd: String,
    pub health_test: String,
    /// Health check timings in nanoseconds as Docker reports them.
    pub health_interval: u64,
    pub health_timeout: u64,
    pub health_retries: u64,
    pub health_log: Vec<HealthProbe>,
    pub memory_limit: u64,
    pub nano_cpus: i64,
    pub pid: i64,
    /// Exit status of the last run; 0 for a container that is still up.
    pub exit_code: i64,
    /// True when the last exit was an OOM kill, which is how a container shows up
    /// after Docker's kernel victim rather than a clean stop.
    pub oom_killed: bool,
}

pub fn container_detail(id: &str) -> Result<ContainerDetail, String> {
    let raw = run_docker(&["inspect", id])?;
    let parsed: Vec<serde_json::Value> =
        serde_json::from_str(&raw).map_err(|e| format!("parse inspect: {e}"))?;
    let c = parsed.first().ok_or("container not found")?;
    Ok(parse_container_detail(c))
}

/// Many containers from one `docker inspect`. The project page reads health, restarts and
/// limits for every member, and one CLI spawn per member is one latency per member.
pub fn container_details(ids: &[String]) -> Result<Vec<ContainerDetail>, String> {
    let valid: Vec<&str> = ids
        .iter()
        .map(String::as_str)
        .filter(|id| {
            !id.is_empty()
                && !id.starts_with('-')
                && id
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'A'..=b'F' | b'.' | b'_' | b'-'))
        })
        .collect();
    if valid.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec!["inspect"];
    args.extend(valid);
    let raw = run_docker(&args)?;
    let parsed: Vec<serde_json::Value> =
        serde_json::from_str(&raw).map_err(|e| format!("parse inspect: {e}"))?;
    Ok(parsed.iter().map(parse_container_detail).collect())
}

fn parse_container_detail(c: &serde_json::Value) -> ContainerDetail {
    let text = |v: &str| c[v].as_str().unwrap_or_default().to_string();

    let arg_list = |path: &[&str]| -> Vec<String> {
        let mut cur = c;
        for key in path {
            cur = &cur[*key];
        }
        cur.as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default()
    };
    let command = {
        let mut parts = arg_list(&["Config", "Entrypoint"]);
        parts.extend(arg_list(&["Config", "Cmd"]));
        if parts.is_empty() {
            vec![text("Path")].into_iter().filter(|s| !s.is_empty()).collect()
        } else {
            parts
        }
        .join(" ")
    };

    let mut mounts = Vec::new();
    if let Some(list) = c["Mounts"].as_array() {
        for m in list {
            mounts.push(ContainerMount {
                source: m["Source"].as_str().unwrap_or_default().to_string(),
                destination: m["Destination"].as_str().unwrap_or_default().to_string(),
                mode: m["Mode"].as_str().unwrap_or_default().to_string(),
                kind: m["Type"].as_str().unwrap_or_default().to_string(),
            });
        }
    }

    let mut networks = Vec::new();
    if let Some(map) = c["NetworkSettings"]["Networks"].as_object() {
        for (name, net) in map {
            networks.push(ContainerNet {
                name: name.clone(),
                ip: net["IPAddress"].as_str().unwrap_or_default().to_string(),
                ipv6: net["GlobalIPv6Address"].as_str().unwrap_or_default().to_string(),
                mac: net["MacAddress"].as_str().unwrap_or_default().to_string(),
                gateway: net["Gateway"].as_str().unwrap_or_default().to_string(),
            });
        }
    }
    networks.sort_by(|a, b| a.name.cmp(&b.name));

    let mut labels: Vec<(String, String)> = c["Config"]["Labels"]
        .as_object()
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())).collect())
        .unwrap_or_default();
    labels.sort_by(|a, b| a.0.cmp(&b.0));

    let env: Vec<(String, String)> = c["Config"]["Env"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .filter_map(|s| s.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
                .collect()
        })
        .unwrap_or_default();

    // Ports the image exposes plus what the runtime actually published. Keys look like
    // `5900/tcp`; a null binding means exposed but not published.
    let mut ports: Vec<ContainerPort> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut push = |key: &str, bindings: Option<&Vec<serde_json::Value>>, ports: &mut Vec<ContainerPort>| {
        let (container, proto) = key.split_once('/').unwrap_or((key, ""));
        let id = format!("{container}/{proto}");
        if !seen.insert(id) {
            return;
        }
        let list: &[serde_json::Value] = bindings.map(|b| b.as_slice()).unwrap_or(&[]);
        if list.is_empty() {
            ports.push(ContainerPort {
                container: container.to_string(),
                proto: proto.to_string(),
                host_ip: String::new(),
                host_port: String::new(),
            });
        } else {
            for b in list {
                ports.push(ContainerPort {
                    container: container.to_string(),
                    proto: proto.to_string(),
                    host_ip: b["HostIp"].as_str().unwrap_or_default().to_string(),
                    host_port: b["HostPort"].as_str().unwrap_or_default().to_string(),
                });
            }
        }
    };
    if let Some(map) = c["NetworkSettings"]["Ports"].as_object() {
        for (key, val) in map {
            push(key, val.as_array(), &mut ports);
        }
    }
    if let Some(map) = c["Config"]["ExposedPorts"].as_object() {
        for key in map.keys() {
            push(key, None, &mut ports);
        }
    }
    ports.sort_by(|a, b| {
        let num = |p: &ContainerPort| p.container.split('-').next().unwrap_or("").parse::<u32>().unwrap_or(0);
        num(a).cmp(&num(b)).then_with(|| a.proto.cmp(&b.proto)).then_with(|| a.host_port.cmp(&b.host_port))
    });

    let health_test = arg_list(&["Config", "Healthcheck", "Test"]).join(" ");
    let health_log = c["State"]["Health"]["Log"]
        .as_array()
        .map(|a| {
            a.iter()
                .rev()
                .take(5)
                .rev()
                .map(|p| HealthProbe {
                    start: p["Start"].as_str().unwrap_or_default().to_string(),
                    exit_code: p["ExitCode"].as_i64().unwrap_or(0),
                    output: p["Output"].as_str().unwrap_or_default().trim().to_string(),
                })
                .collect()
        })
        .unwrap_or_default();

    let entrypoint = arg_list(&["Config", "Entrypoint"]).join(" ");
    let cmd = arg_list(&["Config", "Cmd"]).join(" ");

    ContainerDetail {
        id: text("Id").chars().take(12).collect(),
        name: text("Name").trim_start_matches('/').to_string(),
        image: c["Config"]["Image"].as_str().unwrap_or_default().to_string(),
        image_id: c["Image"].as_str().unwrap_or_default().chars().skip(7).take(12).collect(),
        command,
        created: text("Created"),
        started_at: c["State"]["StartedAt"].as_str().unwrap_or_default().to_string(),
        finished_at: c["State"]["FinishedAt"].as_str().unwrap_or_default().to_string(),
        state: c["State"]["Status"].as_str().unwrap_or_default().to_string(),
        health: c["State"]["Health"]["Status"].as_str().unwrap_or_default().to_string(),
        restart_policy: c["HostConfig"]["RestartPolicy"]["Name"].as_str().unwrap_or_default().to_string(),
        restart_count: c["RestartCount"].as_u64().unwrap_or(0),
        restart_max: c["HostConfig"]["RestartPolicy"]["MaximumRetryCount"].as_u64().unwrap_or(0),
        mounts,
        networks,
        env_count: env.len(),
        env,
        labels,
        ports,
        hostname: c["Config"]["Hostname"].as_str().unwrap_or_default().to_string(),
        workdir: c["Config"]["WorkingDir"].as_str().unwrap_or_default().to_string(),
        user: c["Config"]["User"].as_str().unwrap_or_default().to_string(),
        entrypoint,
        cmd,
        health_test,
        health_interval: c["Config"]["Healthcheck"]["Interval"].as_u64().unwrap_or(0),
        health_timeout: c["Config"]["Healthcheck"]["Timeout"].as_u64().unwrap_or(0),
        health_retries: c["Config"]["Healthcheck"]["Retries"].as_u64().unwrap_or(0),
        health_log,
        memory_limit: c["HostConfig"]["Memory"].as_u64().unwrap_or(0),
        nano_cpus: c["HostConfig"]["NanoCpus"].as_i64().unwrap_or(0),
        pid: c["State"]["Pid"].as_i64().unwrap_or(0),
        exit_code: c["State"]["ExitCode"].as_i64().unwrap_or(0),
        oom_killed: c["State"]["OOMKilled"].as_bool().unwrap_or(false),
    }
}

#[derive(Serialize, Clone)]
pub struct ImageLayer {
    pub created: String,
    pub size: String,
    pub command: String,
}

#[derive(Serialize, Clone)]
pub struct ImageDetail {
    pub id: String,
    pub tags: Vec<String>,
    pub digests: Vec<String>,
    pub size: u64,
    pub created: String,
    pub architecture: String,
    pub os: String,
    pub author: String,
    pub entrypoint: String,
    pub cmd: String,
    pub workdir: String,
    pub user: String,
    pub env_count: usize,
    pub env: Vec<(String, String)>,
    pub labels: Vec<(String, String)>,
    pub exposed_ports: Vec<String>,
    pub volumes: Vec<String>,
    pub layers: usize,
    /// Local build history, newest first. Empty when the client cannot report it.
    pub history: Vec<ImageLayer>,
}

/// `image history` is not available on every client (nerdctl formatting differs), so a
/// failure yields an empty list rather than failing the whole asset view.
fn image_history(id: &str) -> Vec<ImageLayer> {
    let Ok(raw) = run_docker(&[
        "image", "history", "--no-trunc", "--format",
        "{{.CreatedSince}}\t{{.Size}}\t{{.CreatedBy}}", id,
    ]) else {
        return Vec::new();
    };
    raw.lines()
        .filter_map(|line| {
            let mut f = line.splitn(3, '\t');
            let created = f.next()?.trim().to_string();
            let size = f.next()?.trim().to_string();
            let command = f.next().unwrap_or_default().trim().to_string();
            Some(ImageLayer { created, size, command })
        })
        .take(40)
        .collect()
}

pub fn image_detail(id: &str) -> Result<ImageDetail, String> {
    let raw = run_docker(&["image", "inspect", id])?;
    let parsed: Vec<serde_json::Value> =
        serde_json::from_str(&raw).map_err(|e| format!("parse image inspect: {e}"))?;
    let img = parsed.first().ok_or("image not found")?;
    let strings = |v: &serde_json::Value| -> Vec<String> {
        v.as_array()
            .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
            .unwrap_or_default()
    };
    let joined = |v: &serde_json::Value| strings(v).join(" ");
    let env: Vec<(String, String)> = img["Config"]["Env"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .filter_map(|s| s.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let mut labels: Vec<(String, String)> = img["Config"]["Labels"]
        .as_object()
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())).collect())
        .unwrap_or_default();
    labels.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(ImageDetail {
        id: img["Id"].as_str().unwrap_or_default().chars().skip(7).take(12).collect(),
        tags: strings(&img["RepoTags"]),
        digests: strings(&img["RepoDigests"]),
        size: img["Size"].as_u64().unwrap_or(0),
        created: img["Created"].as_str().unwrap_or_default().to_string(),
        architecture: img["Architecture"].as_str().unwrap_or_default().to_string(),
        os: img["Os"].as_str().unwrap_or_default().to_string(),
        author: img["Author"].as_str().unwrap_or_default().to_string(),
        entrypoint: joined(&img["Config"]["Entrypoint"]),
        cmd: joined(&img["Config"]["Cmd"]),
        workdir: img["Config"]["WorkingDir"].as_str().unwrap_or_default().to_string(),
        user: img["Config"]["User"].as_str().unwrap_or_default().to_string(),
        env_count: env.len(),
        env,
        labels,
        exposed_ports: {
            let mut ports: Vec<String> = img["Config"]["ExposedPorts"]
                .as_object()
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default();
            ports.sort();
            ports
        },
        volumes: {
            let mut vols: Vec<String> = img["Config"]["Volumes"]
                .as_object()
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default();
            vols.sort();
            vols
        },
        layers: img["RootFS"]["Layers"].as_array().map(|a| a.len()).unwrap_or(0),
        history: image_history(id),
    })
}

#[derive(Serialize, Clone)]
pub struct VolumeDetail {
    pub name: String,
    pub driver: String,
    pub mountpoint: String,
    pub created: String,
    pub scope: String,
    pub labels: Vec<(String, String)>,
    pub options: Vec<(String, String)>,
    /// `None` when the client cannot report sizes for volumes.
    pub size: Option<u64>,
}

/// Volume sizes only exist in `system df -v`, so read them once and match by name.
fn volume_size(name: &str) -> Option<u64> {
    volume_sizes().into_iter().find(|v| v.name == name).map(|v| v.size)
}

pub fn volume_detail(name: &str) -> Result<VolumeDetail, String> {
    let raw = run_docker(&["volume", "inspect", name])?;
    let parsed: Vec<serde_json::Value> =
        serde_json::from_str(&raw).map_err(|e| format!("parse volume inspect: {e}"))?;
    let v = parsed.first().ok_or("volume not found")?;
    let pairs = |val: &serde_json::Value| -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = val
            .as_object()
            .map(|m| m.iter().map(|(k, x)| (k.clone(), x.as_str().unwrap_or_default().to_string())).collect())
            .unwrap_or_default();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    };
    Ok(VolumeDetail {
        name: v["Name"].as_str().unwrap_or_default().to_string(),
        driver: v["Driver"].as_str().unwrap_or_default().to_string(),
        mountpoint: v["Mountpoint"].as_str().unwrap_or_default().to_string(),
        created: v["CreatedAt"].as_str().unwrap_or_default().to_string(),
        scope: v["Scope"].as_str().unwrap_or_default().to_string(),
        labels: pairs(&v["Labels"]),
        options: pairs(&v["Options"]),
        size: volume_size(name),
    })
}

#[derive(Serialize, Clone)]
pub struct NetworkMember {
    pub id: String,
    pub name: String,
    pub ip: String,
    pub ipv6: String,
    pub mac: String,
}

#[derive(Serialize, Clone)]
pub struct NetworkDetail {
    pub id: String,
    pub name: String,
    pub driver: String,
    pub scope: String,
    pub created: String,
    pub internal: bool,
    pub enable_ipv6: bool,
    pub subnet: String,
    pub gateway: String,
    pub ip_range: String,
    pub labels: Vec<(String, String)>,
    pub options: Vec<(String, String)>,
    pub containers: Vec<NetworkMember>,
}

pub fn network_detail(name: &str) -> Result<NetworkDetail, String> {
    let raw = run_docker(&["network", "inspect", name])?;
    let parsed: Vec<serde_json::Value> =
        serde_json::from_str(&raw).map_err(|e| format!("parse network inspect: {e}"))?;
    let net = parsed.first().ok_or("network not found")?;
    let pairs = |val: &serde_json::Value| -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = val
            .as_object()
            .map(|m| m.iter().map(|(k, x)| (k.clone(), x.as_str().unwrap_or_default().to_string())).collect())
            .unwrap_or_default();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    };
    let mut containers: Vec<NetworkMember> = net["Containers"]
        .as_object()
        .map(|m| {
            m.iter()
                .map(|(id, c)| NetworkMember {
                    id: id.clone(),
                    name: c["Name"].as_str().unwrap_or_default().to_string(),
                    ip: c["IPv4Address"].as_str().unwrap_or_default().to_string(),
                    ipv6: c["IPv6Address"].as_str().unwrap_or_default().to_string(),
                    mac: c["MacAddress"].as_str().unwrap_or_default().to_string(),
                })
                .collect()
        })
        .unwrap_or_default();
    containers.sort_by(|a, b| a.name.cmp(&b.name));
    let ipam = net["IPAM"]["Config"].as_array().and_then(|a| a.first());
    Ok(NetworkDetail {
        id: net["Id"].as_str().unwrap_or_default().chars().take(12).collect(),
        name: net["Name"].as_str().unwrap_or_default().to_string(),
        driver: net["Driver"].as_str().unwrap_or_default().to_string(),
        scope: net["Scope"].as_str().unwrap_or_default().to_string(),
        created: net["Created"].as_str().unwrap_or_default().to_string(),
        internal: net["Internal"].as_bool().unwrap_or(false),
        enable_ipv6: net["EnableIPv6"].as_bool().unwrap_or(false),
        subnet: ipam.and_then(|c| c["Subnet"].as_str()).unwrap_or_default().to_string(),
        gateway: ipam.and_then(|c| c["Gateway"].as_str()).unwrap_or_default().to_string(),
        ip_range: ipam.and_then(|c| c["IPRange"].as_str()).unwrap_or_default().to_string(),
        labels: pairs(&net["Labels"]),
        options: pairs(&net["Options"]),
        containers,
    })
}




