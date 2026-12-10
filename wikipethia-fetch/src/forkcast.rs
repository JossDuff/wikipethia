//! Forkcast adapter: the upgrade tracker at forkcast.org, read through the
//! three JSON indexes the site publishes for machine readers.
//!
//! Forkcast (`ethereum/forkcast`) follows the AllCoreDevs process: protocol
//! calls summarized, and every EIP's inclusion stage per network upgrade. It
//! is the nearest thing to a continuation of `ethereum/pm`'s hand-written
//! notes, which stop in early 2025; its summaries begin that autumn, built
//! from the transcripts a bot has committed to that repository ever since.
//!
//! **Why not a `repo` source.** Nothing here is Markdown. The summaries and
//! records are JSON, and the repository's tarball is 13 MB — most of it the
//! call transcripts this source deliberately leaves out — for a repository
//! pushed several times a day. The site compiles what it renders into a few
//! indexes and documents them in its own `/llms.txt`; a sync is one request
//! for each:
//!
//! - `/search-light.json` — per call: highlights, notes, decisions, targets
//!   and action items. One document per call.
//! - `/api/eips.json` — per EIP: its inclusion stage in each upgrade, with
//!   the dated history, and Forkcast's plain-language account of it. One
//!   document per EIP that Forkcast says something about.
//! - `/api/upgrades.json` — per network upgrade: status and activation. One
//!   document per upgrade, listing its EIPs by stage.
//!
//! **Machine-written, mostly.** The call summaries are produced from the
//! Zoom transcript by a language model, and most EIP records carry
//! `reviewer: "bot"`. That field is kept in the document so a reader can see
//! it; the raw transcripts and chat logs are not ingested at all.
//!
//! No checkpoint: every sync fetches all three files, so there is no state
//! to carry and an Ok sync always leaves the whole mirror on disk. The three
//! are kept or refused together — a reply is written only once all of them
//! have been read into documents the way the index will read them.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use wikipethia_core::{CoreError, Document};

use crate::error::FetchError;
use crate::sync::{Fetcher, SyncIntent, SyncState, SyncStats, write_atomic_bytes};

/// One of the site's indexes: the file it is kept as under
/// `data/<source_id>/`, where the site serves it, and the top-level key
/// holding its records.
struct Index {
    name: &'static str,
    path: &'static str,
    list: &'static str,
}

const CALLS: Index = Index {
    name: "search-light.json",
    path: "/search-light.json",
    list: "calls",
};
const EIPS: Index = Index {
    name: "eips.json",
    path: "/api/eips.json",
    list: "eips",
};
const UPGRADES: Index = Index {
    name: "upgrades.json",
    path: "/api/upgrades.json",
    list: "upgrades",
};
const INDEXES: [&Index; 3] = [&CALLS, &EIPS, &UPGRADES];

/// When the site was last built. It changes on every deploy whether or not
/// anything else did, so it is left out of the "did this change?" question:
/// otherwise every sync would report an update.
const BUILD_STAMP: &str = "generatedAt";

pub struct ForkcastAdapter {
    pub source_id: String,
    /// The site, no trailing slash: `https://forkcast.org`.
    pub base_url: String,
    /// data/<source_id>.
    pub data_dir: PathBuf,
}

impl ForkcastAdapter {
    fn raw_path(&self, index: &Index) -> PathBuf {
        self.data_dir.join(index.name)
    }

    fn url(&self, index: &Index) -> String {
        format!("{}{}", self.base_url, index.path)
    }

    /// Why a reply is not being kept. Refusals happen before the first
    /// write, so the mirror is whatever it was.
    fn refusal(&self, index: &Index, saw: &str) -> FetchError {
        FetchError::Shape(format!(
            "{} did not return Forkcast's `{}` index as this adapter reads it: {saw}. Refusing \
             to keep it as {}/{}; nothing on disk was changed. The site has probably changed — \
             {}/llms.txt describes what it serves",
            self.url(index),
            index.list,
            self.source_id,
            index.name,
            self.base_url
        ))
    }

    /// The reply as JSON, build stamp removed — or a refusal. A moved
    /// endpoint answers with the site's HTML shell, and a broken build could
    /// publish an index with nothing in it; written over the copy on disk,
    /// either would have the next index run delete every document this
    /// source holds.
    fn checked(&self, index: &Index, text: &str) -> Result<Value, FetchError> {
        let body = unmarked(text);
        let mut value: Value = serde_json::from_str(body).map_err(|_| {
            let opening = body.chars().take(512).collect::<String>().to_ascii_lowercase();
            if opening.contains("<!doctype html") || opening.contains("<html") {
                self.refusal(index, "an HTML page")
            } else {
                self.refusal(index, "something that is not JSON")
            }
        })?;
        match value.get(index.list).and_then(Value::as_array) {
            Some(records) if !records.is_empty() => {}
            Some(_) => return Err(self.refusal(index, "an empty list")),
            None => return Err(self.refusal(index, "JSON without that list")),
        }
        strip_build_stamp(&mut value);
        Ok(value)
    }

    /// Whether the three replies, read the way `parse_file` will read them,
    /// still come out as documents — and if not, which index is at fault.
    ///
    /// [`Self::checked`] cannot tell. Nearly every field below the top-level
    /// list is optional, so an index whose inner fields were renamed passes
    /// it and then parses to no documents without an error — which the
    /// index's deletion pass reads as "all removed upstream". And one record
    /// of the wrong shape fails its whole file. Both are caught here, before
    /// anything is written, so the copy on disk stays the last one that
    /// indexed.
    fn vet(&self, calls: &Value, eips: &Value, upgrades: &Value) -> Result<(), FetchError> {
        let calls: Vec<Call> = records(calls, &CALLS).map_err(|why| self.refusal(&CALLS, &why))?;
        let listed = calls.len();
        if self.call_documents(calls).is_empty() {
            return Err(self.refusal(
                &CALLS,
                &format!("{listed} calls, none with a summary in the fields it reads"),
            ));
        }

        let eips: Vec<Eip> = records(eips, &EIPS).map_err(|why| self.refusal(&EIPS, &why))?;
        let upgrades: Vec<Upgrade> =
            records(upgrades, &UPGRADES).map_err(|why| self.refusal(&UPGRADES, &why))?;
        if self.eip_documents(&eips, &upgrades).is_empty() {
            return Err(self.refusal(
                &EIPS,
                &format!("{} EIP records, none saying anything in the fields it reads", eips.len()),
            ));
        }
        // The join the upgrade documents exist for. It rests on a field in
        // each file, so a rename in either leaves every upgrade listing no
        // EIPs — documents still, and empty ones.
        if !upgrades.iter().any(|upgrade| !upgrade.tracked(&eips).is_empty()) {
            return Err(self.refusal(
                &UPGRADES,
                "upgrades none of which an EIP record names as its fork — a field renamed \
                 here or in the EIP index",
            ));
        }
        if self.upgrade_documents(&upgrades, &eips).is_empty() {
            return Err(self.refusal(
                &UPGRADES,
                &format!("{} upgrades, none with a date", upgrades.len()),
            ));
        }
        Ok(())
    }

    /// The copy on disk, build stamp removed. `None` when there is none, or
    /// it does not read as JSON — which is then simply replaced.
    fn held(&self, index: &Index) -> Option<Value> {
        let text = fs::read_to_string(self.raw_path(index)).ok()?;
        let mut value: Value = serde_json::from_str(unmarked(&text)).ok()?;
        strip_build_stamp(&mut value);
        Some(value)
    }

    fn document(&self, id: &str, url: String, title: String, published: String, content: String) -> Document {
        Document {
            id: format!("{}/{id}", self.source_id),
            source: self.source_id.clone(),
            url,
            title,
            // Nobody to name: the summaries are generated, and an EIP
            // record's `author` is the EIP's authors, who did not write
            // Forkcast's account of it.
            author: None,
            published,
            content,
            meta: Map::new(),
        }
    }

    /// One document per call. A call bundled with a breakout appears in the
    /// index twice under one path; both parts go into the call's one
    /// document, because they share the one page a citation can link to.
    fn call_documents(&self, calls: Vec<Call>) -> Vec<Document> {
        let mut order: Vec<String> = Vec::new();
        let mut by_path: BTreeMap<String, Vec<Call>> = BTreeMap::new();
        for call in calls {
            if !by_path.contains_key(&call.path) {
                order.push(call.path.clone());
            }
            by_path.entry(call.path.clone()).or_default().push(call);
        }

        let mut docs = Vec::new();
        for path in order {
            let mut parts = by_path.remove(&path).unwrap_or_default();
            // The call itself first, then its breakouts.
            parts.sort_by_key(|part| part.breakout.is_some());
            let Some(lead) = parts.first() else { continue };
            let title = lead
                .meeting
                .clone()
                .filter(|meeting| !meeting.trim().is_empty())
                .unwrap_or_else(|| call_name(&path));
            let published = iso_day(&lead.date).map(midnight).unwrap_or_default();
            if published.is_empty() {
                eprintln!("warn: {}/calls/{path} has no usable date", self.source_id);
            }

            let mut sections = Vec::new();
            for (i, part) in parts.iter().enumerate() {
                let body = call_sections(&part.entries);
                if body.is_empty() {
                    continue;
                }
                // The lead part needs no heading of its own: it is the title.
                if i > 0 {
                    let heading = part.meeting.as_deref().unwrap_or("Breakout");
                    sections.push(format!("# {heading}"));
                }
                sections.extend(body);
            }
            if sections.is_empty() {
                continue;
            }
            docs.push(self.document(
                &format!("calls/{path}"),
                format!("{}/calls/{path}", self.base_url),
                title,
                published,
                sections.join("\n\n"),
            ));
        }
        docs
    }

    /// One document per EIP that Forkcast says something about. Most records
    /// in the index are bare metadata copied from the EIP — those are the
    /// `eips` source's to hold, and a second copy here would only compete
    /// with the specification in a result list.
    ///
    /// The upgrades are here for their activation dates: a standing recorded
    /// before Forkcast kept dates is dated by the day its upgrade shipped
    /// (see [`Eip::day`]).
    fn eip_documents(&self, eips: &[Eip], upgrades: &[Upgrade]) -> Vec<Document> {
        let activations: Vec<(&str, String)> = upgrades
            .iter()
            .filter_map(|upgrade| Some((upgrade.id.as_str(), upgrade.activated()?)))
            .collect();
        let mut docs = Vec::new();
        for eip in eips.iter().filter(|eip| eip.says_something()) {
            let published = eip.day(&activations).map(|day| midnight(&day)).unwrap_or_default();
            if published.is_empty() {
                eprintln!("warn: {}/eips/{} has no usable date", self.source_id, eip.id);
            }
            docs.push(self.document(
                &format!("eips/{}", eip.id),
                format!("{}/eips/{}", self.base_url, eip.id),
                // Not the bare EIP title: that is the specification's, and
                // this is a different document about the same EIP.
                format!("{} — upgrade status", eip.title),
                published,
                eip.render(),
            ));
        }
        docs
    }

    /// One document per network upgrade: what the site's upgrade page shows,
    /// including which EIPs stand at which stage — joined from the EIP
    /// index, which is also where an upgrade that has not shipped gets its
    /// date (see [`Upgrade::day`]).
    fn upgrade_documents(&self, upgrades: &[Upgrade], eips: &[Eip]) -> Vec<Document> {
        let mut docs = Vec::new();
        for upgrade in upgrades {
            // Listed before any of its EIPs has a dated standing: nothing
            // here says when, and a result without a date cannot be weighed
            // against the ones it disagrees with. It is indexed once it has
            // one.
            let Some(day) = upgrade.day(eips) else {
                eprintln!(
                    "warn: {}/upgrade/{} carries no date yet — not indexed",
                    self.source_id, upgrade.id
                );
                continue;
            };
            let tracked = upgrade.tracked(eips);
            // Only the upgrades Forkcast tracks have a page of their own.
            let url = match &upgrade.url {
                Some(path) => format!("{}{path}", self.base_url),
                None => format!("{}/upgrades", self.base_url),
            };
            docs.push(self.document(
                &format!("upgrade/{}", upgrade.id),
                url,
                upgrade.name.clone(),
                midnight(&day),
                upgrade.render(&tracked),
            ));
        }
        docs
    }
}

impl crate::Adapter for ForkcastAdapter {
    /// Errors when nothing has been synced, like the other kinds: an
    /// explicitly requested index of an unsynced source must not pass with
    /// "0 files".
    fn raw_files(&self) -> Result<Vec<PathBuf>, FetchError> {
        let mut held: Vec<PathBuf> = INDEXES
            .iter()
            .map(|index| self.raw_path(index))
            .filter(|path| path.exists())
            .collect();
        if held.is_empty() {
            return Err(FetchError::Io {
                path: self.raw_path(&CALLS),
                source: io::Error::from(io::ErrorKind::NotFound),
            });
        }
        held.sort();
        Ok(held)
    }

    /// Three requests, always: there is nothing to walk and nothing to
    /// resume, so `limit`, `full` and `force` mean nothing here. A file is
    /// rewritten only when its records changed.
    ///
    /// All three are fetched and vetted before any is kept. The upgrade
    /// documents are built from two of them, and a reply is only known to be
    /// good once it has been read the way the index will read it.
    fn sync(
        &self,
        fetcher: &mut dyn Fetcher,
        _opts: &SyncIntent,
        _state: &SyncState,
    ) -> Result<(SyncStats, Option<SyncState>), FetchError> {
        let mut fetch = |index: &Index| -> Result<(String, Value), FetchError> {
            let text = fetcher.get_text(&self.url(index))?;
            let fresh = self.checked(index, &text)?;
            Ok((text, fresh))
        };
        let calls = fetch(&CALLS)?;
        let eips = fetch(&EIPS)?;
        let upgrades = fetch(&UPGRADES)?;
        self.vet(&calls.1, &eips.1, &upgrades.1)?;

        let mut stats = SyncStats::default();
        for (index, (text, fresh)) in INDEXES.into_iter().zip([calls, eips, upgrades]) {
            let dest = self.raw_path(index);
            let known = dest.exists();
            if self.held(index).is_some_and(|held| held == fresh) {
                stats.skipped += 1;
                continue;
            }
            fs::create_dir_all(&self.data_dir).map_err(|source| FetchError::Io {
                path: self.data_dir.clone(),
                source,
            })?;
            write_atomic_bytes(&dest, unmarked(&text).as_bytes())?;
            if known {
                stats.updated += 1;
                eprintln!("update {}/{}", self.source_id, index.name);
            } else {
                stats.fetched += 1;
                eprintln!("fetch  {}/{}", self.source_id, index.name);
            }
        }
        Ok((stats, None))
    }

    /// The index's deletion pass reads "no document" as "removed upstream".
    /// With one of the three files missing — a write that failed partway, a
    /// file removed by hand — that would be a third of the source.
    fn mirror_complete(&self) -> bool {
        INDEXES.iter().all(|index| self.raw_path(index).exists())
    }

    fn parse_file(&self, path: &Path) -> Result<Vec<Document>, CoreError> {
        let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
        if name == CALLS.name {
            Ok(self.call_documents(read_records(path, &CALLS)?))
        } else if name == EIPS.name {
            // Each of these two reads the other: an upgrade lists its EIPs,
            // and an EIP's undated standing is dated by its upgrade. With
            // the other file missing that is an error, not documents that
            // are quietly emptier or older than they should be.
            let upgrades: Vec<Upgrade> = read_records(&path.with_file_name(UPGRADES.name), &UPGRADES)?;
            Ok(self.eip_documents(&read_records::<Eip>(path, &EIPS)?, &upgrades))
        } else if name == UPGRADES.name {
            let eips: Vec<Eip> = read_records(&path.with_file_name(EIPS.name), &EIPS)?;
            Ok(self.upgrade_documents(&read_records::<Upgrade>(path, &UPGRADES)?, &eips))
        } else {
            Err(CoreError::Parse(format!(
                "{} is not one of Forkcast's indexes",
                path.display()
            )))
        }
    }
}

fn strip_build_stamp(value: &mut Value) {
    if let Some(object) = value.as_object_mut() {
        object.remove(BUILD_STAMP);
    }
}

/// A reply or a file without a leading byte-order mark, which is not part
/// of the JSON and which `serde_json` will not read past.
fn unmarked(text: &str) -> &str {
    text.trim_start_matches('\u{feff}')
}

/// The records of one index file on disk.
fn read_records<T: DeserializeOwned>(path: &Path, index: &Index) -> Result<Vec<T>, CoreError> {
    let text = fs::read_to_string(path)
        .map_err(|e| CoreError::Parse(format!("reading {}: {e}", path.display())))?;
    let root: Value = serde_json::from_str(unmarked(&text))?;
    records(&root, index).map_err(|why| CoreError::Parse(format!("{}: {why}", path.display())))
}

/// An index's records, each read on its own: one that does not fit is named
/// by its position and its `path` or `id`, which the whole list read in one
/// go would not say.
fn records<T: DeserializeOwned>(root: &Value, index: &Index) -> Result<Vec<T>, String> {
    let list = root
        .get(index.list)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("no `{}` list", index.list))?;
    list.iter()
        .enumerate()
        .map(|(at, record)| {
            T::deserialize(record).map_err(|e| {
                let name = ["path", "id"]
                    .iter()
                    .find_map(|key| record.get(key))
                    .map(|name| match name {
                        Value::String(name) => format!(" ({name})"),
                        other => format!(" ({other})"),
                    })
                    .unwrap_or_default();
                format!("`{}` record {}{name} does not fit: {e}", index.list, at + 1)
            })
        })
        .collect()
}

/// `YYYY-MM-DD`, and nothing else: the only date shape these files use.
fn iso_day(date: &str) -> Option<&str> {
    let bytes = date.as_bytes();
    let shaped = bytes.len() == 10
        && bytes.iter().enumerate().all(|(i, b)| match i {
            4 | 7 => *b == b'-',
            _ => b.is_ascii_digit(),
        });
    shaped.then_some(date)
}

fn midnight(day: &str) -> String {
    format!("{day}T00:00:00Z")
}

/// An activation label — `"Dec 3, 2025"` — as `YYYY-MM-DD`. The
/// site calls this field display text, and for an upgrade that has not
/// shipped it is `"TBD"` or a bare year; those are `None`. Display text is
/// also free to spell the month out, so any unambiguous opening of its name
/// is taken: `Sep`, `Sept.`, `September`.
fn label_date(label: &str) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
    ];
    let (month_day, year) = label.trim().split_once(", ")?;
    let (month, day) = month_day.split_once(' ')?;
    let month = month.trim_end_matches('.').to_ascii_lowercase();
    let month = MONTHS
        .iter()
        .position(|name| month.len() >= 3 && name.starts_with(&month))?
        + 1;
    let day: u32 = day.parse().ok()?;
    let year: u32 = year.parse().ok()?;
    ((1..=31).contains(&day) && (1000..=9999).contains(&year))
        .then(|| format!("{year:04}-{month:02}-{day:02}"))
}

/// `fork_status_and_schedule` → `Fork status and schedule`.
fn humanize(slug: &str) -> String {
    let spaced = slug.replace('_', " ");
    let mut chars = spaced.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => spaced,
    }
}

/// A call as people name it: `acdc/193` → `ACDC #193`, the form the call
/// documents' own titles use, so a stage change can be matched to its call.
fn call_name(path: &str) -> String {
    match path.split_once('/') {
        Some((series, number)) => {
            let number = number.trim_start_matches('0');
            format!("{} #{}", series.to_ascii_uppercase(), if number.is_empty() { "0" } else { number })
        }
        None => path.to_string(),
    }
}

/// An inclusion stage under its full name. Forkcast stores the bare word;
/// EIP-7723 defines the stages as "Scheduled for Inclusion" and so on, and
/// the calls speak in the initials ("SFI'd", "CFI'd"). A question arrives in
/// any of the three, so the document carries all of them.
fn stage(status: &str) -> &str {
    match status {
        "Proposed" => "Proposed for Inclusion (PFI)",
        "Considered" => "Considered for Inclusion (CFI)",
        "Scheduled" => "Scheduled for Inclusion (SFI)",
        "Declined" => "Declined for Inclusion (DFI)",
        other => other,
    }
}

/// Stages in the order an upgrade's EIP list reads: what ships, then what
/// might, then what will not. Anything else follows in the order met.
const STAGE_ORDER: [&str; 6] = [
    "Included",
    "Scheduled",
    "Considered",
    "Proposed",
    "Declined",
    "Withdrawn",
];

fn bullets<S: AsRef<str>>(items: impl IntoIterator<Item = S>) -> String {
    items
        .into_iter()
        .map(|item| format!("- {}", item.as_ref().trim()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A field that may be absent or `null` and means the same either way.
fn or_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Deserialize)]
struct Call {
    /// `<series>/<number>` — the call's page, and its document id.
    path: String,
    #[serde(default, deserialize_with = "or_default")]
    date: String,
    meeting: Option<String>,
    /// Set on the second entry of a call that was bundled with a breakout.
    breakout: Option<String>,
    #[serde(default, deserialize_with = "or_default")]
    entries: Vec<Entry>,
}

/// One line of a call's summary. Each also carries a `timestamp`, an offset
/// into the recording, which is not kept: thousands of `00:35:46`s are
/// noise to both search arms, and the page the document links to has them.
#[derive(Deserialize)]
struct Entry {
    kind: String,
    #[serde(default, deserialize_with = "or_default")]
    text: String,
    category: Option<String>,
    owner: Option<String>,
    heading: Option<String>,
}

/// A call's entries as Markdown blocks, decisions first: what was decided
/// is what a call is cited for.
fn call_sections(entries: &[Entry]) -> Vec<String> {
    let of = |kind: &'static str| entries.iter().filter(move |entry| entry.kind == kind);
    let mut blocks = Vec::new();
    let mut section = |heading: &str, items: Vec<String>| {
        if !items.is_empty() {
            blocks.push(format!("## {heading}"));
            blocks.push(bullets(items));
        }
    };

    section("Key decisions", of("decision").map(|e| e.text.clone()).collect());
    section("Targets", of("target").map(|e| e.text.clone()).collect());
    section(
        "Action items",
        of("action")
            .map(|e| match e.owner.as_deref().map(str::trim) {
                Some(owner) if !owner.is_empty() => format!("{} — owner: {owner}", e.text.trim()),
                _ => e.text.clone(),
            })
            .collect(),
    );

    let mut categories: Vec<(&str, Vec<&str>)> = Vec::new();
    for entry in of("highlight") {
        let category = entry.category.as_deref().unwrap_or_default();
        match categories.iter_mut().find(|(name, _)| *name == category) {
            Some((_, items)) => items.push(&entry.text),
            None => categories.push((category, vec![&entry.text])),
        }
    }
    if !categories.is_empty() {
        blocks.push("## Highlights".to_string());
        for (category, items) in categories {
            if !category.is_empty() {
                blocks.push(format!("### {}", humanize(category)));
            }
            blocks.push(bullets(items));
        }
    }

    let mut notes = of("note").peekable();
    if notes.peek().is_some() {
        blocks.push("## Notes".to_string());
    }
    for note in notes {
        // A note's text opens by repeating its heading.
        let heading = note.heading.as_deref().unwrap_or_default().trim();
        let body = note.text.strip_prefix(heading).unwrap_or(&note.text).trim();
        if !heading.is_empty() {
            blocks.push(format!("### {heading}"));
        }
        if !body.is_empty() {
            blocks.push(body.to_string());
        }
    }

    // A kind added upstream after this was written: kept, under its own
    // name, rather than dropped without a word.
    const KNOWN: [&str; 5] = ["decision", "target", "action", "highlight", "note"];
    let mut others: Vec<&str> = Vec::new();
    for entry in entries {
        if !KNOWN.contains(&entry.kind.as_str()) && !others.contains(&entry.kind.as_str()) {
            others.push(&entry.kind);
        }
    }
    for kind in others {
        blocks.push(format!("## {}", humanize(kind)));
        blocks.push(bullets(
            entries.iter().filter(|entry| entry.kind == kind).map(|entry| &entry.text),
        ));
    }
    blocks
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Eip {
    id: u64,
    /// `EIP-7805: Fork-choice enforced Inclusion Lists (FOCIL)`.
    title: String,
    /// The EIP's own one-line description.
    #[serde(default, deserialize_with = "or_default")]
    description: String,
    #[serde(default, deserialize_with = "or_default")]
    created_date: String,
    /// Who vetted Forkcast's prose: `bot` (nobody yet), `expert`, `staff`.
    #[serde(default, deserialize_with = "or_default")]
    reviewer: String,
    #[serde(default, deserialize_with = "or_default")]
    fork_relationships: Vec<ForkRelationship>,
    #[serde(default, deserialize_with = "or_default")]
    layman_description: String,
    #[serde(default, deserialize_with = "or_default")]
    benefits: Vec<String>,
    #[serde(default, deserialize_with = "or_default")]
    tradeoffs: Vec<String>,
    #[serde(default, deserialize_with = "or_default")]
    stakeholder_impacts: BTreeMap<String, Described>,
    #[serde(default, deserialize_with = "or_default")]
    north_star_alignment: BTreeMap<String, Described>,
    #[serde(default, deserialize_with = "or_default")]
    faq: Vec<Faq>,
    #[serde(default, deserialize_with = "or_default")]
    supporting_documents: Vec<Link>,
}

#[derive(Deserialize, Default)]
struct Described {
    #[serde(default, deserialize_with = "or_default")]
    description: String,
}

#[derive(Deserialize)]
struct Faq {
    #[serde(default, deserialize_with = "or_default")]
    question: String,
    #[serde(default, deserialize_with = "or_default")]
    answer: String,
}

#[derive(Deserialize)]
struct Link {
    #[serde(default, deserialize_with = "or_default")]
    label: String,
    #[serde(default, deserialize_with = "or_default")]
    url: String,
}

/// One EIP's standing in one network upgrade.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ForkRelationship {
    /// Unaccented: `Hegota`, where the upgrade's own name is `Hegotá`.
    fork_name: String,
    /// Oldest first; the last entry is where the EIP stands now.
    #[serde(default, deserialize_with = "or_default")]
    status_history: Vec<StageChange>,
    #[serde(default, deserialize_with = "or_default")]
    is_headliner: bool,
    #[serde(default, deserialize_with = "or_default")]
    was_headliner_candidate: bool,
    /// Names only. The records also hold each champion's Discord, Telegram
    /// and email; a person's contact details are not the corpus's to carry.
    #[serde(default, deserialize_with = "or_default")]
    champions: Vec<Champion>,
    #[serde(default, deserialize_with = "or_default")]
    presentation_history: Vec<Presentation>,
    notice: Option<Notice>,
}

#[derive(Deserialize)]
struct StageChange {
    status: String,
    /// `acdc/193` — the call the change was made on, when recorded.
    call: Option<String>,
    date: Option<String>,
}

#[derive(Deserialize)]
struct Champion {
    #[serde(default, deserialize_with = "or_default")]
    name: String,
}

#[derive(Deserialize)]
struct Presentation {
    #[serde(rename = "type", default, deserialize_with = "or_default")]
    kind: String,
    date: Option<String>,
    call: Option<String>,
    link: Option<String>,
}

#[derive(Deserialize)]
struct Notice {
    #[serde(default, deserialize_with = "or_default")]
    title: String,
    #[serde(default, deserialize_with = "or_default")]
    text: String,
}

/// ` — 2026-12-10, ACDC #193`, with whichever halves are known.
fn when_and_where(date: Option<&str>, call: Option<&str>) -> String {
    let parts: Vec<String> = date
        .and_then(iso_day)
        .map(str::to_string)
        .into_iter()
        .chain(call.map(call_name))
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!(" — {}", parts.join(", "))
    }
}

impl ForkRelationship {
    fn current(&self) -> Option<&str> {
        self.status_history.last().map(|change| change.status.as_str())
    }

    /// The latest dated stage change. Entries made before Forkcast recorded
    /// dates have none.
    fn last_change(&self) -> Option<&str> {
        self.status_history
            .iter()
            .filter_map(|change| change.date.as_deref().and_then(iso_day))
            .max()
    }

    /// Whether the stage the EIP stands at now is one Forkcast dated.
    fn current_is_dated(&self) -> bool {
        self.status_history
            .last()
            .is_some_and(|change| change.date.as_deref().and_then(iso_day).is_some())
    }

    fn render(&self, blocks: &mut Vec<String>) {
        let current = self.current().map(stage).unwrap_or("no stage recorded");
        blocks.push(format!("### {}: {current}", self.fork_name));

        let mut standing = Vec::new();
        if self.is_headliner {
            standing.push("Headliner for this upgrade.".to_string());
        } else if self.was_headliner_candidate {
            standing.push("Was a headliner candidate for this upgrade.".to_string());
        }
        let champions: Vec<&str> = self
            .champions
            .iter()
            .map(|champion| champion.name.trim())
            .filter(|name| !name.is_empty())
            .collect();
        if !champions.is_empty() {
            standing.push(format!("Champions: {}.", champions.join(", ")));
        }
        if !standing.is_empty() {
            blocks.push(standing.join(" "));
        }

        blocks.push(bullets(self.status_history.iter().map(|change| {
            format!(
                "{}{}",
                stage(&change.status),
                when_and_where(change.date.as_deref(), change.call.as_deref())
            )
        })));

        if let Some(notice) = &self.notice {
            let text = [notice.title.trim(), notice.text.trim()]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(": ");
            if !text.is_empty() {
                blocks.push(text);
            }
        }

        if !self.presentation_history.is_empty() {
            blocks.push(format!(
                "Presentations:\n{}",
                bullets(self.presentation_history.iter().map(|presentation| {
                    let link = match presentation.link.as_deref() {
                        Some(link) if !link.trim().is_empty() => format!(": {}", link.trim()),
                        _ => String::new(),
                    };
                    format!(
                        "{}{}{link}",
                        humanize(&presentation.kind),
                        when_and_where(presentation.date.as_deref(), presentation.call.as_deref())
                    )
                }))
            ));
        }
    }
}

/// The stakeholder groups and north stars, under the names the site shows.
/// A key met that is not listed here is shown as it is.
const LABELS: [(&str, &str); 11] = [
    ("endUsers", "End users"),
    ("appDevs", "Application developers"),
    ("walletDevs", "Wallet developers"),
    ("toolingInfra", "Tooling and infrastructure"),
    ("layer2s", "Layer 2s"),
    ("stakersNodes", "Stakers and node operators"),
    ("clClients", "Consensus-layer clients"),
    ("elClients", "Execution-layer clients"),
    ("scaleL1", "Scale L1"),
    ("scaleBlobs", "Scale blobs"),
    ("improveUX", "Improve UX"),
];

/// `- End users: …` for each entry that says something, in [`LABELS`]
/// order, then any unlisted key.
fn described(entries: &BTreeMap<String, Described>) -> Vec<String> {
    let listed = LABELS
        .iter()
        .filter_map(|(key, label)| entries.get(*key).map(|entry| (*label, entry)));
    let unlisted = entries
        .iter()
        .filter(|(key, _)| !LABELS.iter().any(|(listed, _)| listed == key))
        .map(|(key, entry)| (key.as_str(), entry));
    listed
        .chain(unlisted)
        .filter(|(_, entry)| !entry.description.trim().is_empty())
        .map(|(label, entry)| format!("{label}: {}", entry.description.trim()))
        .collect()
}

impl Eip {
    /// Whether the record holds anything the EIP itself does not.
    fn says_something(&self) -> bool {
        !self.fork_relationships.is_empty()
            || !self.layman_description.trim().is_empty()
            || !self.benefits.is_empty()
            || !self.tradeoffs.is_empty()
            || !self.stakeholder_impacts.is_empty()
            || !self.north_star_alignment.is_empty()
            || !self.faq.is_empty()
    }

    /// The day the newest thing this record says dates from, given the
    /// activation day of each upgrade that has shipped, by id.
    ///
    /// A stage change carries its date. A standing recorded before Forkcast
    /// kept dates carries none; where its upgrade has shipped, it was
    /// certainly so by the day that upgrade activated, and that day is used.
    /// The EIP's creation date can be years before the decision the record
    /// states, so it is left for a record with nothing better: prose and no
    /// standing, or an undated standing in an upgrade still ahead, which
    /// nothing bounds.
    fn day(&self, activations: &[(&str, String)]) -> Option<String> {
        self.fork_relationships
            .iter()
            .flat_map(|standing| {
                let changed = standing.last_change().map(str::to_string);
                let shipped = (!standing.current_is_dated())
                    .then(|| {
                        activations
                            .iter()
                            .find(|(id, _)| standing.fork_name.eq_ignore_ascii_case(id))
                            .map(|(_, day)| day.clone())
                    })
                    .flatten();
                [changed, shipped].into_iter().flatten()
            })
            .max()
            .or_else(|| iso_day(&self.created_date).map(str::to_string))
    }

    /// Where the EIP stands in an upgrade, by the upgrade's id (`hegota`).
    fn standing_in(&self, upgrade_id: &str) -> Option<&ForkRelationship> {
        self.fork_relationships
            .iter()
            .find(|relationship| relationship.fork_name.eq_ignore_ascii_case(upgrade_id))
    }

    /// Inclusion first — it is what the record is for, and the part that
    /// changes — then Forkcast's account of the EIP.
    fn render(&self) -> String {
        let mut blocks = Vec::new();
        if !self.description.trim().is_empty() {
            blocks.push(self.description.trim().to_string());
        }
        if !self.fork_relationships.is_empty() {
            blocks.push("## Upgrade inclusion".to_string());
            for relationship in &self.fork_relationships {
                relationship.render(&mut blocks);
            }
        }

        let mut section = |heading: &str, body: String| {
            if !body.trim().is_empty() {
                blocks.push(format!("## {heading}"));
                blocks.push(body.trim().to_string());
            }
        };
        section("In plain terms", self.layman_description.clone());
        section("Benefits", bullets(&self.benefits));
        section("Trade-offs", bullets(&self.tradeoffs));
        section("Stakeholder impacts", bullets(described(&self.stakeholder_impacts)));
        section("North star alignment", bullets(described(&self.north_star_alignment)));
        section(
            "FAQ",
            self.faq
                .iter()
                .filter(|faq| !faq.question.trim().is_empty())
                .map(|faq| format!("### {}\n\n{}", faq.question.trim(), faq.answer.trim()))
                .collect::<Vec<_>>()
                .join("\n\n"),
        );
        section(
            "Supporting documents",
            bullets(
                self.supporting_documents
                    .iter()
                    .filter(|link| !link.url.trim().is_empty())
                    .map(|link| format!("{}: {}", link.label.trim(), link.url.trim())),
            ),
        );
        if !self.reviewer.trim().is_empty() {
            blocks.push(format!("Forkcast reviewer: {}", self.reviewer.trim()));
        }
        blocks.join("\n\n")
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Upgrade {
    /// `glamsterdam` — also how EIP records name the fork, case aside.
    id: String,
    name: String,
    /// `Live`, `Upcoming`, `Planning`.
    #[serde(default, deserialize_with = "or_default")]
    status: String,
    #[serde(default, deserialize_with = "or_default")]
    description: String,
    #[serde(default, deserialize_with = "or_default")]
    tagline: String,
    /// Display text: a date once shipped, `TBD` or a year before.
    activation_date_label: Option<String>,
    activation_details: Option<Activation>,
    #[serde(default, deserialize_with = "or_default")]
    highlights: String,
    /// The upgrade's page on the site, as a path. Absent for the upgrades
    /// Forkcast lists without tracking.
    url: Option<String>,
    meta_eip_link: Option<String>,
    /// Forkcast's estimate of mainnet activation, `YYYY-MM-DD`.
    projected_activation: Option<String>,
    #[serde(default, deserialize_with = "or_default")]
    client_team_perspectives: Vec<Perspective>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Activation {
    block_number: Option<u64>,
    epoch_number: Option<u64>,
    slot_number: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Perspective {
    #[serde(default, deserialize_with = "or_default")]
    team_name: String,
    #[serde(default, deserialize_with = "or_default")]
    team_type: String,
    headliner_blog_post_url: Option<String>,
    candidate_blog_post_url: Option<String>,
}

impl Upgrade {
    fn is_live(&self) -> bool {
        self.status == "Live"
    }

    /// The day it activated on mainnet — once it has, and its label reads
    /// as a date.
    fn activated(&self) -> Option<String> {
        self.is_live()
            .then(|| self.activation_date_label.as_deref().and_then(label_date))
            .flatten()
    }

    /// The day this upgrade's record dates from: its activation once it has
    /// shipped; before that, the last day one of its EIPs changed stage,
    /// which is when its scope last moved. The file's only timestamp is the
    /// site's build time, and dating a document by that would rewrite it on
    /// every deploy. `None` while nothing about the upgrade carries a date.
    fn day(&self, eips: &[Eip]) -> Option<String> {
        self.activated().or_else(|| {
            eips.iter()
                .filter_map(|eip| eip.standing_in(&self.id))
                .filter_map(ForkRelationship::last_change)
                .max()
                .map(str::to_string)
        })
    }

    /// The EIPs with a standing in this upgrade, lowest number first.
    fn tracked<'a>(&self, eips: &'a [Eip]) -> Vec<(&'a Eip, &'a ForkRelationship)> {
        let mut tracked: Vec<_> = eips
            .iter()
            .filter_map(|eip| eip.standing_in(&self.id).map(|standing| (eip, standing)))
            .collect();
        tracked.sort_by_key(|(eip, _)| eip.id);
        tracked
    }

    fn render(&self, tracked: &[(&Eip, &ForkRelationship)]) -> String {
        let mut blocks = Vec::new();
        for text in [self.description.trim(), self.tagline.trim()] {
            if !text.is_empty() && !blocks.iter().any(|block| block == text) {
                blocks.push(text.to_string());
            }
        }

        let mut facts = Vec::new();
        if !self.status.is_empty() {
            facts.push(format!("Status: {}.", self.status));
        }
        let label = self.activation_date_label.as_deref().unwrap_or_default().trim();
        let details: Vec<String> = self
            .activation_details
            .iter()
            .flat_map(|at| {
                [
                    ("block", at.block_number),
                    ("epoch", at.epoch_number),
                    ("slot", at.slot_number),
                ]
            })
            .filter_map(|(unit, number)| number.map(|number| format!("{unit} {number}")))
            .collect();
        let details = if details.is_empty() {
            String::new()
        } else {
            format!(" ({})", details.join(", "))
        };
        if self.is_live() {
            if !label.is_empty() || !details.is_empty() {
                facts.push(format!("Activated on mainnet: {label}{details}."));
            }
        } else if !label.is_empty() {
            facts.push(format!("Mainnet activation: {label}."));
        }
        // The site's own caveat about this field, kept attached to the
        // number: it is the kind of date that gets quoted as a schedule.
        // And a second one, ours. The estimate moves without any EIP
        // changing stage, so it can be newer than the day this record is
        // dated by (see `day`) — and a reader told to take a projection as
        // of its document's date would otherwise place it there.
        if let Some(projected) = self.projected_activation.as_deref().and_then(iso_day) {
            let undated = if self.is_live() {
                ""
            } else {
                " Forkcast does not say when it made this estimate; this record's date is the \
                 day the upgrade's EIP list last changed, which can be earlier."
            };
            facts.push(format!(
                "Projected mainnet activation: {projected} — Forkcast's current planning \
                 estimate, not an announced date.{undated}"
            ));
        }
        if !self.highlights.trim().is_empty() {
            facts.push(format!("Highlights: {}.", self.highlights.trim().trim_end_matches('.')));
        }
        if let Some(link) = self.meta_eip_link.as_deref().filter(|link| !link.trim().is_empty()) {
            facts.push(format!("Hardfork meta thread: {}", link.trim()));
        }
        if !facts.is_empty() {
            blocks.push(facts.join("\n"));
        }

        if !tracked.is_empty() {
            blocks.push("## EIPs by inclusion stage".to_string());
            let mut stages: Vec<&str> = STAGE_ORDER.to_vec();
            for (_, standing) in tracked {
                if let Some(current) = standing.current()
                    && !stages.contains(&current)
                {
                    stages.push(current);
                }
            }
            for name in stages {
                let at_stage: Vec<String> = tracked
                    .iter()
                    .filter(|(_, standing)| standing.current() == Some(name))
                    .map(|(eip, standing)| {
                        let headliner = if standing.is_headliner { " (headliner)" } else { "" };
                        format!("{}{headliner}", eip.title.trim())
                    })
                    .collect();
                if !at_stage.is_empty() {
                    blocks.push(format!("### {}", stage(name)));
                    blocks.push(bullets(at_stage));
                }
            }
        }

        let perspectives: Vec<String> = self
            .client_team_perspectives
            .iter()
            .filter_map(|team| {
                let links: Vec<String> = [
                    ("headliner view", &team.headliner_blog_post_url),
                    ("candidate EIPs", &team.candidate_blog_post_url),
                ]
                .into_iter()
                .filter_map(|(what, url)| {
                    let url = url.as_deref()?.trim();
                    (!url.is_empty()).then(|| format!("{what}: {url}"))
                })
                .collect();
                if links.is_empty() || team.team_name.trim().is_empty() {
                    return None;
                }
                let layer = match team.team_type.trim() {
                    "" => String::new(),
                    layer => format!(" ({layer})"),
                };
                Some(format!("{}{layer} — {}", team.team_name.trim(), links.join("; ")))
            })
            .collect();
        if !perspectives.is_empty() {
            blocks.push("## Client team perspectives".to_string());
            blocks.push(bullets(perspectives));
        }
        blocks.join("\n\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_activation_label_is_a_date_only_once_the_upgrade_has_one() {
        assert_eq!(label_date("Dec 3, 2025").as_deref(), Some("2025-12-03"));
        assert_eq!(label_date("Sep 15, 2022").as_deref(), Some("2022-09-15"));
        // Display text, so the month may be spelled out or abbreviated otherwise.
        assert_eq!(label_date("Sept 15, 2022").as_deref(), Some("2022-09-15"));
        assert_eq!(label_date("Sept. 15, 2022").as_deref(), Some("2022-09-15"));
        assert_eq!(label_date("June 3, 2027").as_deref(), Some("2027-06-03"));
        assert_eq!(label_date("may 7, 2025").as_deref(), Some("2025-05-07"));
        // Too short to be one month: "Ju" opens June and July.
        assert_eq!(label_date("Ju 3, 2027"), None);
        // What an upgrade that has not shipped carries instead.
        assert_eq!(label_date("TBD"), None);
        assert_eq!(label_date("2027"), None);
        assert_eq!(label_date("Smarch 3, 2025"), None);
    }

    #[test]
    fn only_a_plain_iso_day_counts_as_a_date() {
        assert_eq!(iso_day("2026-12-10"), Some("2026-12-10"));
        assert_eq!(iso_day("2026-12-10T17:31:16Z"), None);
        assert_eq!(iso_day("Dec 10, 2026"), None);
        assert_eq!(iso_day(""), None);
    }

    #[test]
    fn a_call_reference_reads_the_way_call_titles_do() {
        assert_eq!(call_name("acdc/193"), "ACDC #193");
        assert_eq!(call_name("zkevm/009"), "ZKEVM #9");
        assert_eq!(call_name("unshaped"), "unshaped");
    }

    #[test]
    fn stages_carry_their_full_name_and_initials() {
        assert_eq!(stage("Scheduled"), "Scheduled for Inclusion (SFI)");
        assert_eq!(stage("Considered"), "Considered for Inclusion (CFI)");
        // Stages EIP-7723 gives no longer name to pass through.
        assert_eq!(stage("Included"), "Included");
        assert_eq!(stage("Networking"), "Networking");
    }

    #[test]
    fn a_category_slug_becomes_a_heading() {
        assert_eq!(humanize("fork_status_and_schedule"), "Fork status and schedule");
        assert_eq!(humanize("headliner_proposal"), "Headliner proposal");
        assert_eq!(humanize(""), "");
    }
}

