//! The Eth R&D Discord, as archived by EF DevOps at
//! github.com/ethereum/eth-rnd-archive: one directory per channel, one JSON
//! file per day of activity, threads nested under
//! `<channel>/_threads/<thread>/`. Each file is an array of messages.
//!
//! Not a `repo` source, for two reasons. The repository is ~430 MB (mostly
//! attachments) and is pushed to hourly, so a tarball per update would move
//! hundreds of megabytes to learn about a few kilobytes of chat. And a day of
//! chat is not a markdown file: it parses into a transcript, not a page.
//!
//! So this kind lists instead of downloading. One request reads the branch's
//! head commit, one reads the root tree (a hash per channel directory), one
//! per *changed* channel lists its files with their blob hashes, and only
//! files whose hash differs from the copy we hold are fetched — each from
//! raw.githubusercontent.com, pinned to that one commit so a push landing
//! mid-sync cannot mix two snapshots.
//!
//! Raw layout under the data dir:
//!   files/<channel>/YYYY-MM-DD.json                     a channel day
//!   files/<channel>/_threads/<thread>/YYYY-MM-DD.json   a thread day
//!   state/<channel>.json                                hashes of the above
//!
//! Two records of "what do we hold", doing different jobs (the same split
//! `sync.rs` makes for forums):
//!
//! - `state/<channel>.json`, for resumability. Written after every file, so
//!   an interrupted first sync — thousands of requests — resumes where it
//!   stopped. It describes the files on this disk and nothing else.
//! - [`SyncState::blobs`], for a downloaded corpus. A download carries the
//!   documents and the checkpoint but no raw files; without this map its
//!   first update would refetch every file, one request each.
//!
//! One message is not a document. The median message is under 150
//! characters, below the embedding floor, and the archive records no message
//! ids to cite. A day of a channel (or of a thread) is the unit that has a
//! URL, a date, and enough text to mean something.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use wikipethia_core::{CoreError, Document};

use crate::adapter::Adapter;
use crate::discourse::null_as_default;
use crate::error::FetchError;
use crate::repo::{branch_atom_url, head_sha, percent_encode_path, repo_api_url, short_sha};
use crate::sync::{Fetcher, SyncIntent, SyncState, SyncStats, write_atomic_bytes};

pub struct DiscordArchiveAdapter {
    pub source_id: String,
    /// "https://github.com/ethereum/eth-rnd-archive" — no trailing slash.
    pub repo_url: String,
    pub branch: String,
    /// Channel directories to ingest — `paths` in sources.toml.
    pub channels: Vec<String>,
    /// data/<source_id>.
    pub data_dir: PathBuf,
}

/// A git tree as GitHub's API returns it.
#[derive(Deserialize)]
struct Tree {
    /// GitHub cuts a listing off past 100,000 entries and says so here.
    #[serde(default)]
    truncated: bool,
    #[serde(default)]
    tree: Vec<TreeEntry>,
}

#[derive(Deserialize)]
struct TreeEntry {
    path: String,
    /// "blob" or "tree".
    #[serde(rename = "type")]
    kind: String,
    sha: String,
}

/// What this disk holds of one channel.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct ChannelState {
    /// The channel's tree hash, recorded only once a pass over the channel
    /// has run to its end. Empty until then, so an interrupted pass is
    /// listed again rather than skipped as done.
    tree: String,
    /// Whether that pass left every file it listed on this disk. A pass on a
    /// downloaded corpus does not: it skips files on the checkpoint's word,
    /// and they are still absent afterwards. Without this, a later run that
    /// no longer has that excuse would read `tree` as "fully mirrored" and
    /// never fetch them.
    complete: bool,
    /// Repo-relative path → blob hash of the copy on disk.
    blobs: BTreeMap<String, String>,
}

/// One archived message. Every field tolerates `null` and absence: one odd
/// message must not cost the whole day its document.
#[derive(Deserialize)]
struct RawMessage {
    #[serde(default, deserialize_with = "null_as_default")]
    author: String,
    #[serde(default, deserialize_with = "null_as_default")]
    category: String,
    #[serde(default, deserialize_with = "null_as_default")]
    content: String,
    #[serde(default, deserialize_with = "null_as_default")]
    created_at: String,
    /// The archive's README spells this key "attachements"; its files say
    /// "attachments". Read both.
    #[serde(default, alias = "attachements", deserialize_with = "null_as_default")]
    attachments: Vec<RawAttachment>,
}

#[derive(Deserialize)]
struct RawAttachment {
    #[serde(default, deserialize_with = "null_as_default")]
    origin_name: String,
}

/// Bots that relay another chat network into Discord. Each of their
/// messages is someone else's, prefixed with that person's name in angle
/// brackets: `<potuz0> No that obviously doesn't work for ssz`.
///
/// Measured over the ten channels ingested on 2026-12-09: 2,199 of 55,499
/// messages, 689 of them in `post-quantum`, where the relay carried most of
/// the conversation. Credited to the bot, a day reads as one participant
/// talking to itself, and "who argued what" — the thing chat is searched
/// for — is answered with a bot's name.
///
/// A fixed list, not a guess from the name or the shape of a message:
/// people open messages with `<@mention>` and write `<T>` all the time. A
/// relay bot this list does not know keeps its messages under its own name,
/// with the speaker still legible in the text.
const BRIDGE_BOTS: [&str; 3] = ["bridge-bot", "eth2_gitter_bot", "chat-bridge"];

/// The relayed speaker and what they said, if `content` opens the way a
/// bridge bot writes: `<name>` and then whitespace or nothing at all (a
/// relayed attachment arrives as the bare name).
///
/// A name is one token. Anything Discord itself writes in angle brackets —
/// a mention, a channel, an emoji — is not a name, and neither is a URL.
fn bridged(content: &str) -> Option<(&str, &str)> {
    let (name, said) = content.trim_start().strip_prefix('<')?.split_once('>')?;
    let is_name = !name.is_empty()
        && name.len() <= 64
        && !name.contains(|c: char| c.is_whitespace() || c == '<' || c == '/')
        && discord_token(name).is_none();
    let ends_the_name = said.is_empty() || said.starts_with(char::is_whitespace);
    (is_name && ends_the_name).then(|| (name, said.trim_start()))
}

/// `YYYY-MM-DD.json` — the only file name the archive gives a day.
fn is_day_file(name: &str) -> bool {
    let bytes = name.as_bytes();
    let digits = |range: std::ops::Range<usize>| bytes[range].iter().all(u8::is_ascii_digit);
    bytes.len() == 15
        && name.ends_with(".json")
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && digits(0..4)
        && digits(5..7)
        && digits(8..10)
}

/// Whether a path *inside a channel directory* is ours to ingest: a channel
/// day, or a thread day exactly one thread deep. Everything else —
/// `attachments/` and its binaries above all — is left alone.
///
/// Also the gate on what a listing may write to disk. The listing arrives
/// over the network, so a thread name that would climb out of the data dir
/// is refused here rather than trusted to never occur.
fn wanted_in_channel(rel: &str) -> bool {
    match rel.split('/').collect::<Vec<_>>().as_slice() {
        [file] => is_day_file(file),
        ["_threads", thread, file] => {
            is_day_file(file) && !matches!(*thread, "" | "." | "..") && !thread.contains('\\')
        }
        _ => false,
    }
}

/// What one of Discord's angle-bracket tokens should read as, or `None` if
/// the brackets held something else (a URL, a comparison, ordinary text).
///
/// The archive stores mentions as the raw ids Discord uses internally and
/// does not resolve them. Left in, each is an 18-digit token that matches
/// nothing a person would search for and sits in the embedding as noise.
fn discord_token(inner: &str) -> Option<String> {
    let is_id = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if let Some(role) = inner.strip_prefix("@&") {
        return is_id(role).then(|| "@role".to_string());
    }
    if let Some(user) = inner.strip_prefix('@') {
        return is_id(user.strip_prefix('!').unwrap_or(user)).then(|| "@user".to_string());
    }
    if let Some(channel) = inner.strip_prefix('#') {
        return is_id(channel).then(|| "#channel".to_string());
    }
    // Custom emoji: `:name:id`, or `a:name:id` when animated.
    let emoji = inner.strip_prefix('a').unwrap_or(inner).strip_prefix(':')?;
    let (name, id) = emoji.split_once(':')?;
    (!name.is_empty() && is_id(id)).then(|| format!(":{name}:"))
}

/// A message's text with Discord's unresolved id tokens made readable.
fn clean_message(content: &str) -> String {
    let mut out = String::with_capacity(content.len());
    let mut rest = content;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let token = tail
            .find('>')
            .and_then(|end| discord_token(&tail[1..end]).map(|text| (text, end)));
        match token {
            Some((text, end)) => {
                out.push_str(&text);
                rest = &tail[end + 1..];
            }
            None => {
                out.push('<');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

/// Close whatever code fence or display-math region a message leaves open.
///
/// The chunker (`wikipethia_core::chunk`) tracks both across a whole
/// document, a line at a time: a line starting with three backticks toggles
/// a fence, a line with an odd number of `$$` toggles math, and blank lines
/// inside either do not end a block. In a forum post that is one author's
/// markup. Here a document is many people's messages end to end, and chat is
/// casual about closing either — a one-line fenced quote, opening and closing
/// on the same line, counts as an opening by that rule. Left alone, that one
/// message swallows every later speaker into a single block, which is then
/// cut every 2,000 characters wherever that falls.
///
/// This repeats the chunker's rule on purpose. If that rule changes, this
/// must change with it.
fn close_open_blocks(body: &mut String) {
    let (mut in_fence, mut in_math) = (false, false);
    for line in body.lines() {
        if !in_math && line.trim().starts_with("```") {
            in_fence = !in_fence;
        } else if !in_fence && line.matches("$$").count() % 2 == 1 {
            in_math = !in_math;
        }
    }
    if in_fence {
        body.push_str("\n```");
    }
    if in_math {
        body.push_str("\n$$");
    }
}

/// Discord's `2026-12-04T19:26:18.755000+00:00` as the corpus writes dates:
/// `2026-12-04T19:26:18Z`. `published` strings are compared as text, so one
/// source using a different UTC spelling would sort wrongly against the rest.
/// Anything that is not plainly UTC falls back to the file's own date.
fn normalise_timestamp(created_at: &str, date: &str) -> String {
    let utc = created_at.ends_with("+00:00") || created_at.ends_with('Z');
    match created_at.get(..19) {
        Some(seconds) if utc && seconds.starts_with(date) => format!("{seconds}Z"),
        _ => format!("{date}T00:00:00Z"),
    }
}

impl DiscordArchiveAdapter {
    fn files_dir(&self) -> PathBuf {
        self.data_dir.join("files")
    }

    fn state_path(&self, channel: &str) -> PathBuf {
        self.data_dir.join("state").join(format!("{channel}.json"))
    }

    fn archive_err(&self, detail: impl Into<String>) -> FetchError {
        FetchError::Archive {
            source_id: self.source_id.clone(),
            detail: detail.into(),
        }
    }

    /// Missing or unreadable reads as "nothing held", which costs a listing
    /// and can never skip a fetch.
    fn load_channel_state(&self, channel: &str) -> ChannelState {
        fs::read_to_string(self.state_path(channel))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn save_channel_state(&self, channel: &str, state: &ChannelState) -> Result<(), FetchError> {
        let path = self.state_path(channel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| FetchError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        write_atomic_bytes(&path, &serde_json::to_vec(state)?)
    }

    /// "https://api.github.com/repos/{owner}/{repo}/git/trees/{sha}". The
    /// API accepts a commit hash where it wants a tree, which is how the
    /// root listing is pinned to the head commit.
    fn tree_url(&self, sha: &str, recursive: bool) -> String {
        let suffix = if recursive { "?recursive=1" } else { "" };
        format!("{}/git/trees/{sha}{suffix}", repo_api_url(&self.repo_url))
    }

    /// "https://raw.githubusercontent.com/{owner}/{repo}/{commit}/{path}".
    /// Thread directories carry spaces, `#`, `@` and brackets, all of which
    /// an unencoded URL would either reject or read as something else.
    fn raw_url(&self, commit: &str, relpath: &str) -> String {
        let ownerrepo = self
            .repo_url
            .trim_start_matches("https://github.com/")
            .trim_end_matches('/');
        format!(
            "https://raw.githubusercontent.com/{ownerrepo}/{commit}/{}",
            percent_encode_path(relpath)
        )
    }

    fn fetch_tree(&self, fetcher: &mut dyn Fetcher, url: &str) -> Result<Tree, FetchError> {
        // GitHub answers a spent unauthenticated quota with a 403, which the
        // client reports as a status, or a 429, which it retries and then
        // reports as retries exhausted. Either way a bare "HTTP 403" or
        // "gave up after 5 attempts" says nothing about waiting an hour.
        let rate_limited = |status: u16| {
            self.archive_err(format!(
                "GitHub refused the listing at {url} (HTTP {status}) — most likely its \
                 limit of 60 unauthenticated API requests an hour per IP address, which \
                 these listings share with the repo sources' branch checks. Files already \
                 fetched are kept: run the sync again in an hour and it resumes"
            ))
        };
        let body = fetcher.get_text(url).map_err(|err| match err {
            FetchError::Status { status: 403, .. } => rate_limited(403),
            FetchError::RetriesExhausted { ref last_error, .. } if last_error.contains("429") => {
                rate_limited(429)
            }
            other => other,
        })?;
        let tree: Tree = serde_json::from_str(&body)?;
        // A truncated listing looks exactly like a channel that lost files,
        // and the prune pass would act on it.
        if tree.truncated {
            return Err(self.archive_err(format!(
                "GitHub truncated the listing at {url} — refusing to sync this channel \
                 from a partial view"
            )));
        }
        Ok(tree)
    }

    /// Whether a channel's last completed pass left every listed file on
    /// this disk, and all of them are still there.
    ///
    /// The stamp in `state/` and the files in `files/` are separate things a
    /// person can delete separately. `rm -rf data/<id>/files` is the natural
    /// way to ask for a refetch, and a stamp trusted without this check
    /// would answer it with "unchanged" — after which the index, finding no
    /// raw files and nothing to say the mirror is absent, would unindex the
    /// whole source.
    fn intact(&self, local: &ChannelState) -> bool {
        let files_dir = self.files_dir();
        local.complete && local.blobs.keys().all(|path| files_dir.join(path).is_file())
    }

    /// Every file of ours in one channel, as (repo-relative path, blob hash),
    /// sorted so a `--limit` run and a resumed run walk in the same order.
    fn list_channel(
        &self,
        fetcher: &mut dyn Fetcher,
        channel: &str,
        tree_sha: &str,
    ) -> Result<Vec<(String, String)>, FetchError> {
        let tree = self.fetch_tree(fetcher, &self.tree_url(tree_sha, true))?;
        let mut files: Vec<(String, String)> = tree
            .tree
            .into_iter()
            .filter(|entry| entry.kind == "blob" && wanted_in_channel(&entry.path))
            .map(|entry| (format!("{channel}/{}", entry.path), entry.sha))
            .collect();
        files.sort();
        Ok(files)
    }

    /// Repo-relative paths of one channel's files on disk. A channel never
    /// synced is simply empty.
    fn channel_files_on_disk(&self, channel: &str) -> Vec<String> {
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            let Ok(entries) = fs::read_dir(dir) else { return };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, out);
                } else {
                    out.push(path);
                }
            }
        }
        let root = self.files_dir().join(channel);
        let mut found = Vec::new();
        walk(&root, &mut found);
        let mut paths: Vec<String> = found
            .iter()
            .filter_map(|path| {
                let rel = path.strip_prefix(&root).ok()?.to_string_lossy().replace('\\', "/");
                wanted_in_channel(&rel).then(|| format!("{channel}/{rel}"))
            })
            .collect();
        paths.sort();
        paths
    }

    fn relpath_of(&self, path: &Path) -> String {
        path.strip_prefix(self.files_dir())
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/")
    }

    /// The manifest settings that decide which files a commit yields. Stored
    /// beside the head hash so adding a channel to `paths` is acted on even
    /// while upstream stands still. Sorted: reordering the list changes
    /// nothing about what is kept.
    fn config_fingerprint(&self) -> String {
        let mut channels = self.channels.clone();
        channels.sort();
        format!("{}|{}", self.branch, channels.join(","))
    }
}

impl Adapter for DiscordArchiveAdapter {
    /// Every configured channel has had a pass run to its end. Not so after
    /// an interrupted sync, a `--limit` run, or a pass that skipped a file —
    /// and in all three the files on disk are a slice of the source, so the
    /// index must not read the rest as deleted.
    fn mirror_complete(&self) -> bool {
        self.channels
            .iter()
            .all(|channel| !self.load_channel_state(channel).tree.is_empty())
    }

    /// Only the configured channels. A channel dropped from `paths` keeps its
    /// files on disk but stops being listed here, and the index's own prune
    /// pass then removes its documents.
    fn raw_files(&self) -> Result<Vec<PathBuf>, FetchError> {
        let files_dir = self.files_dir();
        // Never synced: say so, the way every other kind does, rather than
        // report an empty source that indexes to nothing.
        fs::read_dir(&files_dir).map_err(|source| FetchError::Io {
            path: files_dir.clone(),
            source,
        })?;
        let mut paths: Vec<PathBuf> = self
            .channels
            .iter()
            .flat_map(|channel| self.channel_files_on_disk(channel))
            .map(|relpath| files_dir.join(relpath))
            .collect();
        paths.sort();
        paths.dedup();
        Ok(paths)
    }

    fn sync(
        &self,
        fetcher: &mut dyn Fetcher,
        opts: &SyncIntent,
        state: &SyncState,
    ) -> Result<(SyncStats, Option<SyncState>), FetchError> {
        let files_dir = self.files_dir();
        fs::create_dir_all(&files_dir).map_err(|source| FetchError::Io {
            path: files_dir.clone(),
            source,
        })?;

        // Unlike a repo, which can fall back to downloading whatever the
        // branch holds, nothing here works without the commit: it is what
        // every later request is pinned to.
        let atom = fetcher.get_text(&branch_atom_url(&self.repo_url, &self.branch))?;
        let head = head_sha(&atom).ok_or_else(|| {
            self.archive_err(format!(
                "no commit in the {:?} branch feed of {} — cannot pin a snapshot",
                self.branch, self.repo_url
            ))
        })?;
        let fingerprint = self.config_fingerprint();

        // `full` and `force` both mean "do not take anyone's word for it":
        // list every channel, and judge each file by the copy on disk alone.
        let widen = opts.full || opts.force;
        // On a downloaded corpus the documents exist and the files do not,
        // so the checkpoint speaks for a file that is not on disk. Anywhere
        // else a missing file is simply missing, and trusting the checkpoint
        // there would leave a wiped mirror empty forever.
        let trust_checkpoint = opts.mirror_absent && !widen;

        if !widen
            && opts.limit.is_none()
            && state.head_sha == head
            && state.config_fingerprint == fingerprint
            && (trust_checkpoint
                || self.channels.iter().all(|channel| {
                    let local = self.load_channel_state(channel);
                    !local.tree.is_empty() && self.intact(&local)
                }))
        {
            eprintln!("sync {}: unchanged at {}", self.source_id, short_sha(&head));
            return Ok((SyncStats::default(), None));
        }

        // Every configured channel must exist before anything is touched. A
        // renamed channel would otherwise read as one that lost all its
        // files, and the prune pass would oblige.
        let root = self.fetch_tree(fetcher, &self.tree_url(&head, false))?;
        let mut channel_trees: Vec<(&str, String)> = Vec::with_capacity(self.channels.len());
        for channel in &self.channels {
            match root
                .tree
                .iter()
                .find(|entry| entry.path == *channel && entry.kind == "tree")
            {
                Some(entry) => channel_trees.push((channel, entry.sha.clone())),
                None => {
                    return Err(self.archive_err(format!(
                        "channel {channel:?} is not a directory in {} at {} — it may have \
                         been renamed; check `paths` in sources.toml. Nothing was changed",
                        self.repo_url,
                        short_sha(&head)
                    )));
                }
            }
        }

        let mut stats = SyncStats::default();
        // What the advanced checkpoint will say this corpus reflects.
        let mut blobs: BTreeMap<String, String> = BTreeMap::new();
        let mut cut_short = false;

        'channels: for (channel, tree_sha) in channel_trees {
            let mut local = self.load_channel_state(channel);

            // Same tree hash as the last completed pass: nothing in this
            // channel moved, and no request is needed to know it — provided
            // the files that pass accounted for are actually here, or this
            // is a downloaded corpus, where they are not meant to be.
            if !widen && local.tree == tree_sha && (trust_checkpoint || self.intact(&local)) {
                if trust_checkpoint {
                    let prefix = format!("{channel}/");
                    blobs.extend(
                        state
                            .blobs
                            .iter()
                            .filter(|(path, _)| path.starts_with(&prefix))
                            .map(|(path, sha)| (path.clone(), sha.clone())),
                    );
                }
                blobs.extend(local.blobs.clone());
                continue;
            }

            let listing = self.list_channel(fetcher, channel, &tree_sha)?;
            let on_disk = self.channel_files_on_disk(channel);
            // A channel that lists NOTHING of ours while files sit on disk is
            // a layout change upstream, not a mass deletion.
            if listing.is_empty() && !on_disk.is_empty() {
                return Err(self.archive_err(format!(
                    "channel {channel:?} lists no day files upstream but {} are on disk — \
                     refusing to prune them. The archive's layout probably changed",
                    on_disk.len()
                )));
            }

            // From here the disk may stop matching the last completed pass,
            // so its stamp comes off first. Left on, a pass that died
            // partway would be skipped as done the next time upstream's
            // tree matched the old hash.
            if !local.tree.is_empty() || local.complete {
                local.tree.clear();
                local.complete = false;
                self.save_channel_state(channel, &local)?;
            }

            let is_current = |path: &String, sha: &String, local: &ChannelState| {
                if opts.force {
                    return false;
                }
                let held = if files_dir.join(path).is_file() {
                    local.blobs.get(path)
                } else if trust_checkpoint {
                    state.blobs.get(path)
                } else {
                    None
                };
                held == Some(sha)
            };

            // One request per file at 1 rps: say what that will cost before
            // spending it, or a first sync is an hour of unexplained output.
            // Under `--limit` the walk stops early, so the estimate is capped
            // by what is left of the limit rather than promising the channel.
            let room = opts
                .limit
                .map_or(usize::MAX, |limit| limit.saturating_sub(stats.processed()));
            let pending = listing
                .iter()
                .filter(|(path, sha)| !is_current(path, sha, &local))
                .count()
                .min(room);
            if pending > 0 {
                eprintln!(
                    "sync {}: #{channel}: {pending} of {} files to fetch (~{pending}s at 1 request/s)",
                    self.source_id,
                    listing.len()
                );
            }

            // Files that came back as something other than a day of chat.
            let mut refused = 0usize;
            let mut refused_in_a_row = 0usize;
            for (path, sha) in &listing {
                if opts.limit.is_some_and(|limit| stats.processed() >= limit) {
                    cut_short = true;
                    break 'channels;
                }
                if is_current(path, sha, &local) {
                    stats.skipped += 1;
                    blobs.insert(path.clone(), sha.clone());
                    continue;
                }
                let dest = files_dir.join(path);
                // "Updated" is about the corpus, not this disk: a downloader
                // fetching a file their documents already reflect an older
                // version of is updating it.
                let known = dest.is_file() || state.blobs.contains_key(path);
                let body = fetcher.get_text(&self.raw_url(&head, path))?;
                // An HTML error page or a Git LFS pointer served with a 200
                // must not land on disk as a day of chat. One such file is
                // upstream's problem and must not cost the source every file
                // and channel sorted after it: skip it, record nothing for
                // it, and it is asked for again next run. Several in a row
                // is the host, not the files — stop spending requests on it.
                if !serde_json::from_str::<Value>(&body).is_ok_and(|value| value.is_array()) {
                    refused += 1;
                    refused_in_a_row += 1;
                    if refused_in_a_row >= 3 {
                        return Err(FetchError::Shape(format!(
                            "{path} at {} is not a JSON array of messages, and neither \
                             were the two files before it — this looks like the host \
                             rather than the archive; nothing further was fetched",
                            short_sha(&head)
                        )));
                    }
                    eprintln!(
                        "warn: {path} at {} is not a JSON array of messages — skipped; \
                         the next sync asks for it again",
                        short_sha(&head)
                    );
                    continue;
                }
                refused_in_a_row = 0;
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent).map_err(|source| FetchError::Io {
                        path: parent.to_path_buf(),
                        source,
                    })?;
                }
                write_atomic_bytes(&dest, body.as_bytes())?;
                // Persisted per file: this is the resumability.
                local.blobs.insert(path.clone(), sha.clone());
                self.save_channel_state(channel, &local)?;
                if known {
                    stats.updated += 1;
                    eprintln!("update {path}");
                } else {
                    stats.fetched += 1;
                    eprintln!("fetch  {path}");
                }
                blobs.insert(path.clone(), sha.clone());
            }

            // A `--limit` run saw an arbitrary slice: it may neither prune
            // nor claim the channel is done.
            if opts.limit.is_none() {
                let listed: BTreeSet<&String> = listing.iter().map(|(path, _)| path).collect();
                for path in &on_disk {
                    if !listed.contains(path) {
                        let _ = fs::remove_file(files_dir.join(path));
                        stats.pruned += 1;
                        eprintln!("prune  {path} (removed upstream)");
                    }
                }
                local.blobs.retain(|path, _| listed.contains(path));
                // A pass that had to skip a file is not done with this
                // channel: left unstamped, it is listed again next run.
                if refused == 0 {
                    local.tree = tree_sha;
                    local.complete =
                        listing.iter().all(|(path, _)| files_dir.join(path).is_file());
                }
                self.save_channel_state(channel, &local)?;
            }
        }

        // Claimed last, and only by a walk that saw everything.
        let advanced = (!cut_short && opts.limit.is_none()).then(|| SyncState {
            head_sha: head,
            config_fingerprint: fingerprint,
            blobs,
            ..state.clone()
        });
        Ok((stats, advanced))
    }

    fn parse_file(&self, path: &Path) -> Result<Vec<Document>, CoreError> {
        let relpath = self.relpath_of(path);
        let parts: Vec<&str> = relpath.split('/').collect();
        let (channel, thread, file) = match parts.as_slice() {
            [channel, file] => (*channel, None, *file),
            [channel, "_threads", thread, file] => (*channel, Some(*thread), *file),
            _ => {
                return Err(CoreError::Parse(format!(
                    "{relpath}: neither a channel day nor a thread day"
                )));
            }
        };
        let date = file.strip_suffix(".json").unwrap_or(file);

        let text = fs::read_to_string(path)
            .map_err(|e| CoreError::Parse(format!("reading {}: {e}", path.display())))?;
        // Message by message, so a malformed one costs itself and not the
        // day. Sync records a file's hash once it is fetched and never asks
        // for it again, so a day that failed to parse whole would fail on
        // every index run until upstream happened to rewrite it.
        let entries: Vec<Value> = serde_json::from_str(&text)?;
        let mut messages: Vec<RawMessage> = Vec::with_capacity(entries.len());
        for (position, entry) in entries.into_iter().enumerate() {
            match serde_json::from_value(entry) {
                Ok(message) => messages.push(message),
                Err(err) => eprintln!("warn: {relpath}: skipping message {position}: {err}"),
            }
        }

        let mut content = String::new();
        let mut participants: Vec<String> = Vec::new();
        let mut kept = 0usize;
        let mut first_timestamp: Option<&str> = None;
        // (speaker, HH:MM) of the header currently in force.
        let mut heading: Option<(&str, &str)> = None;
        // Relay bots whose messages were credited to the people they relayed.
        let mut bridges: Vec<&str> = Vec::new();
        for message in &messages {
            let mut author = match message.author.trim() {
                "" => "unknown",
                name => name,
            };
            let mut said = message.content.as_str();
            if let Some(bot) = BRIDGE_BOTS.iter().find(|bot| **bot == author)
                && let Some((speaker, rest)) = bridged(said)
            {
                author = speaker;
                said = rest;
                if !bridges.contains(bot) {
                    bridges.push(bot);
                }
            }
            let mut body = clean_message(said);
            close_open_blocks(&mut body);
            for attachment in &message.attachments {
                if !body.is_empty() {
                    body.push('\n');
                }
                match attachment.origin_name.trim() {
                    "" => body.push_str("[attachment]"),
                    name => body.push_str(&format!("[attachment: {name}]")),
                }
            }
            // The archive cannot capture GIFs, so a GIF-only message arrives
            // with no content at all.
            if body.is_empty() {
                continue;
            }
            if !content.is_empty() {
                content.push_str("\n\n");
            }
            // A header whenever the speaker or the minute changes, in the
            // same paragraph as the message under it so a chunk boundary
            // cannot part them. Only a burst — one person, one minute —
            // runs on without one. Heading each speaker just once was
            // wrong about time: a message sent at 17:00 sat under a 09:00
            // header whenever nobody else had spoken in between. Times are
            // UTC, as `published` is.
            let time = message.created_at.get(11..16).unwrap_or_default();
            if heading != Some((author, time)) {
                match time {
                    "" => content.push_str(&format!("**{author}**\n")),
                    time => content.push_str(&format!("**{author}** · {time}\n")),
                }
                heading = Some((author, time));
            }
            content.push_str(&body);
            kept += 1;
            first_timestamp.get_or_insert(message.created_at.as_str());
            if !participants.iter().any(|p| p == author) {
                participants.push(author.to_string());
            }
        }
        if kept == 0 {
            return Ok(Vec::new());
        }

        // A channel day carries its date in the title because search keeps
        // at most two results per (source, title): without it a whole
        // channel, however many days deep, could never show a third. A
        // thread's days share its title deliberately — that same cap then
        // treats the thread as one conversation, as it does a forum topic.
        let title = match thread {
            Some(thread) => format!("#{channel} › {thread}"),
            None => format!("#{channel} — {date}"),
        };

        let mut meta = Map::new();
        meta.insert("channel".into(), Value::String(channel.to_string()));
        if let Some(thread) = thread {
            meta.insert("thread".into(), Value::String(thread.to_string()));
        }
        if let Some(category) = messages.iter().map(|m| m.category.trim()).find(|c| !c.is_empty()) {
            meta.insert("category".into(), Value::String(category.to_string()));
        }
        meta.insert(
            "participants".into(),
            Value::Array(participants.into_iter().map(Value::String).collect()),
        );
        meta.insert("messages".into(), Value::from(kept));
        // The names above are then not all Discord usernames: some are the
        // handles people used on the network the bot relayed from.
        if !bridges.is_empty() {
            meta.insert(
                "bridges".into(),
                Value::Array(bridges.iter().map(|bot| Value::String(bot.to_string())).collect()),
            );
        }

        Ok(vec![Document {
            id: format!(
                "{}/{}",
                self.source_id,
                relpath.strip_suffix(".json").unwrap_or(&relpath)
            ),
            source: self.source_id.clone(),
            // The day file on GitHub is the only public address a message
            // has: the archive records no message ids, and a Discord link
            // opens only for members of the server.
            url: format!(
                "{}/blob/{}/{}",
                self.repo_url,
                self.branch,
                percent_encode_path(&relpath)
            ),
            title,
            // Many voices, no one author; the names are in the transcript,
            // where search finds them, and in `meta.participants`.
            author: None,
            published: normalise_timestamp(first_timestamp.unwrap_or_default(), date),
            content,
            meta,
        }])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_day_files_and_single_level_threads_are_wanted() {
        assert!(wanted_in_channel("2026-11-24.json"));
        assert!(wanted_in_channel("_threads/pq-devnet-2/2026-12-08.json"));
        assert!(wanted_in_channel("_threads/Reg 8483 being included in [hegota-/2026-11-20.json"));
        // Binaries, LFS pointers, and anything nested differently.
        assert!(!wanted_in_channel("attachments/0c03dd.bin"));
        assert!(!wanted_in_channel("_threads/pq-devnet-2/attachments/0c03dd.bin"));
        assert!(!wanted_in_channel("_threads/2026-12-08.json"));
        assert!(!wanted_in_channel("notes.json"));
        assert!(!wanted_in_channel("2026-11-24.json.tmp"));
        assert!(!wanted_in_channel("2026-1-24.json"));
    }

    /// The listing is network input, and its paths become file paths.
    #[test]
    fn a_thread_name_cannot_climb_out_of_the_channel() {
        assert!(!wanted_in_channel("_threads/../2026-12-08.json"));
        assert!(!wanted_in_channel("_threads/./2026-12-08.json"));
        assert!(!wanted_in_channel("_threads//2026-12-08.json"));
        assert!(!wanted_in_channel("_threads/a\\b/2026-12-08.json"));
    }

    #[test]
    fn unresolved_ids_become_readable_and_real_text_survives() {
        assert_eq!(
            clean_message("cc <@755590043632140352> and <@!543900561460822016>"),
            "cc @user and @user"
        );
        assert_eq!(clean_message("ask <@&1504670813339652169> in <#1504670813339652169>"), "ask @role in #channel");
        assert_eq!(clean_message("nice <:leanvm:1567078962721595514> <a:party:42>"), "nice :leanvm: :party:");
        // Not tokens: an autolink, a comparison, a generic, a bare bracket.
        assert_eq!(clean_message("see <https://eips.ethereum.org/EIPS/eip-8141>"), "see <https://eips.ethereum.org/EIPS/eip-8141>");
        assert_eq!(clean_message("if a < b and c > d"), "if a < b and c > d");
        assert_eq!(clean_message("Vec<u8> and <@notanid>"), "Vec<u8> and <@notanid>");
        assert_eq!(clean_message("trailing <"), "trailing <");
        assert_eq!(clean_message("  \n "), "");
    }

    fn closed(body: &str) -> String {
        let mut body = body.to_string();
        close_open_blocks(&mut body);
        body
    }

    #[test]
    fn a_message_cannot_leave_a_fence_or_math_region_open() {
        // Opens and closes on one line: an opening, by the chunker's rule.
        assert_eq!(closed("```the spec says X```"), "```the spec says X```\n```");
        assert_eq!(closed("```rust\nlet x = 1;"), "```rust\nlet x = 1;\n```");
        assert_eq!(closed("costs $$ and more"), "costs $$ and more\n$$");
        // Already balanced, or nothing to balance: untouched.
        assert_eq!(closed("```rust\nlet x = 1;\n```"), "```rust\nlet x = 1;\n```");
        assert_eq!(closed("$$x^2$$ inline"), "$$x^2$$ inline");
        assert_eq!(closed("plain `code` text"), "plain `code` text");
        // `$$` inside a fence is code, not math.
        assert_eq!(closed("```\necho $$\n```"), "```\necho $$\n```");
    }

    #[test]
    fn a_relayed_message_names_its_speaker() {
        assert_eq!(
            bridged("<potuz0> No that obviously doesn't work for ssz"),
            Some(("potuz0", "No that obviously doesn't work for ssz"))
        );
        assert_eq!(bridged("<vbuterin>\nline two"), Some(("vbuterin", "line two")));
        // A relayed attachment: the name and nothing else.
        assert_eq!(bridged("<corcoranwill>"), Some(("corcoranwill", "")));
        // Not a relayed name: Discord's own bracket tokens, a URL, a
        // generic, a comparison, or brackets that are not at the start.
        assert_eq!(bridged("<@!191378736254287874> pinging you here"), None);
        assert_eq!(bridged("<#598292067260825641> is the channel"), None);
        assert_eq!(bridged("<:leanvm:1567078962721595514> nice"), None);
        assert_eq!(bridged("<https://eips.ethereum.org/EIPS/eip-8141> see"), None);
        assert_eq!(bridged("<T>::default() works"), None);
        assert_eq!(bridged("<two words> hello"), None);
        assert_eq!(bridged("a <b> c"), None);
        assert_eq!(bridged(""), None);
    }

    #[test]
    fn timestamps_are_written_the_way_the_corpus_writes_them() {
        assert_eq!(
            normalise_timestamp("2026-12-04T19:26:18.755000+00:00", "2026-12-04"),
            "2026-12-04T19:26:18Z"
        );
        assert_eq!(normalise_timestamp("2026-12-04T19:26:18Z", "2026-12-04"), "2026-12-04T19:26:18Z");
        // Not UTC, not this file's day, or not a timestamp: the file's date.
        assert_eq!(
            normalise_timestamp("2026-12-04T19:26:18+02:00", "2026-12-04"),
            "2026-12-04T00:00:00Z"
        );
        assert_eq!(
            normalise_timestamp("2026-12-05T00:00:01+00:00", "2026-12-04"),
            "2026-12-04T00:00:00Z"
        );
        assert_eq!(normalise_timestamp("", "2026-12-04"), "2026-12-04T00:00:00Z");
    }
}
