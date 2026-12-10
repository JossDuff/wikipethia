//! sources.toml — the manifest of corpus sources. Adding a source of an
//! existing kind must be an edit here and nothing else (the M6 gate).
//!
//! Parsing is two-stage: a flat `RawSource` with every per-kind field
//! optional (so `deny_unknown_fields` keeps working — serde's tagged enums
//! silently drop it), then per-kind validation into the typed
//! [`SourceSpec`].

use std::fs;
use std::path::PathBuf;

use anyhow::{Context, bail};
use wikipethia_fetch::{
    Adapter, DiscordArchiveAdapter, DiscourseAdapter, FeedAdapter, ForkcastAdapter, PageAdapter,
    RepoAdapter,
};
use serde::Deserialize;

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    sources: Vec<RawSource>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct RawSource {
    id: String,
    kind: Kind,
    url: String,
    tier: String,
    // Per-kind fields — validated per kind below.
    // repo:
    branch: Option<String>,
    paths: Option<Vec<String>>,
    /// repo: canonical-URL template. page: the rendered page to cite.
    doc_url: Option<String>,
    /// Extensions to ingest, without dots. Defaults to `["md"]`, which is
    /// every source that predates execution-specs' Python.
    file_types: Option<Vec<String>>,
    // page:
    /// The document's own publication date, `YYYY-MM-DD`.
    published: Option<String>,
    author: Option<String>,
    // feed:
    /// A CSS selector for the byline on an article page.
    author_selector: Option<String>,
    /// CSS selectors for elements to leave out of an article's text.
    drop_selectors: Option<Vec<String>>,
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Discourse,
    Repo,
    Feed,
    Page,
    DiscordArchive,
    Forkcast,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Discourse => "discourse",
            Kind::Repo => "repo",
            Kind::Feed => "feed",
            Kind::Page => "page",
            Kind::DiscordArchive => "discord_archive",
            Kind::Forkcast => "forkcast",
        }
    }

    /// Kinds that run an open-ended crawl loop against their host. The
    /// per-host politeness rule is enforced by host-uniqueness for these;
    /// repo sources make a bounded handful of requests and are exempt. A
    /// page makes exactly one and forkcast exactly three — not crawls, but
    /// held to a host of their own by a check of their own in `parse`.
    ///
    /// A Discord archive crawls: its first sync is a request per day file,
    /// thousands of them — against raw.githubusercontent.com, not the
    /// github.com of its `url`, which is why the host checks ask
    /// [`Source::request_host`] rather than reading the URL.
    fn crawls(self) -> bool {
        matches!(self, Kind::Discourse | Kind::Feed | Kind::DiscordArchive)
    }
}

#[derive(Debug)]
pub struct Manifest {
    pub sources: Vec<Source>,
}

#[derive(Debug)]
pub struct Source {
    /// Directory under data/ and the doc-id prefix — stable forever.
    pub id: String,
    pub kind: Kind,
    pub url: String,
    /// Opaque source-quality label carried on every search result.
    pub tier: String,
    pub spec: SourceSpec,
}

impl Source {
    /// The host this source's rate-limited requests actually land on — what
    /// the one-request-per-second-per-host checks must compare.
    ///
    /// For every kind but one that is the host of `url`. A Discord archive
    /// is declared by its github.com repository but fetches its files from
    /// raw.githubusercontent.com; judged by its `url`, a page hosted there
    /// would pass the "only source on its host" rule while sharing a host
    /// with a crawl of thousands of requests.
    fn request_host(&self) -> &str {
        match self.kind {
            Kind::DiscordArchive => "raw.githubusercontent.com",
            _ => host(&self.url),
        }
    }

    /// The URL to show a reader for this source: where its documents live,
    /// not necessarily what is fetched. They differ for a page, whose `url`
    /// is a raw Markdown file and whose `doc_url` is the page people cite.
    pub fn public_url(&self) -> &str {
        match &self.spec {
            SourceSpec::Page { doc_url, .. } => doc_url,
            _ => &self.url,
        }
    }
}

#[derive(Debug)]
pub enum SourceSpec {
    Discourse,
    Repo {
        branch: String,
        paths: Vec<String>,
        doc_url: String,
        /// Extensions without dots, never empty (defaulted to `["md"]`).
        file_types: Vec<String>,
    },
    Feed {
        /// Where an article page states its author, for a feed that does not.
        author_selector: Option<String>,
        /// Elements inside the article that are page furniture, not text.
        drop_selectors: Vec<String>,
        /// A fixed author for the whole feed, when neither it nor its pages
        /// name one.
        author: Option<String>,
    },
    Page {
        doc_url: String,
        /// `YYYY-MM-DD`, validated.
        published: String,
        author: Option<String>,
    },
    DiscordArchive {
        branch: String,
        /// Channel directories at the repository root — `paths` in the
        /// manifest. Never empty.
        channels: Vec<String>,
    },
    /// forkcast.org's published indexes. Declares nothing beyond `url`.
    Forkcast,
}

impl Manifest {
    pub fn load() -> anyhow::Result<Self> {
        let text = fs::read_to_string("sources.toml").context(
            "reading sources.toml — the manifest is committed at the repo root; \
             run from there",
        )?;
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let raw: RawManifest = toml::from_str(text).context("parsing sources.toml")?;
        if raw.sources.is_empty() {
            bail!("sources.toml: no [[sources]] entries");
        }
        let mut sources: Vec<Source> = Vec::with_capacity(raw.sources.len());
        for raw_source in raw.sources {
            let source = validate(raw_source)?;
            if sources.iter().any(|s| s.id == source.id) {
                bail!("sources.toml: duplicate source id {:?}", source.id);
            }
            if sources.iter().any(|s| s.url == source.url) {
                bail!("sources.toml: duplicate source url {:?}", source.url);
            }
            // The "one request per second per host" hard rule (CLAUDE.md) is
            // implemented as one sequential rate-limited client per SOURCE —
            // per-host only if no two CRAWLING sources share a host. Repo
            // sources (one tarball + a bounded set of commit-feed requests,
            // through the same client) are exempt: github.com hosting several
            // repos is the normal case, and the worst effect is a single
            // sub-second boundary between two sources' bounded request runs.
            if source.kind.crawls()
                && sources
                    .iter()
                    .any(|s| s.kind.crawls() && s.request_host() == source.request_host())
            {
                bail!(
                    "sources.toml: {:?} shares a host with an earlier crawling source — \
                     two crawls on one host would each get their own rate limiter and \
                     break the one-request-per-second-per-host rule",
                    source.id
                );
            }
            // A page is one request from a fresh client, which nothing
            // throttles: next to another page on its host, or at either end
            // of a crawl of it, that request lands inside the same second.
            // Fetched once, so it could only happen on the first build — and
            // the rule has no "only once" clause. Forkcast is the same case
            // with less excuse: three requests, paced against each other but
            // not against another source's, and on every sync.
            let unpaced = |kind: Kind| matches!(kind, Kind::Page | Kind::Forkcast);
            let meets_a_page = |a: &Source, b: &Source| {
                (unpaced(a.kind) && (unpaced(b.kind) || b.kind.crawls()))
                    && a.request_host() == b.request_host()
            };
            if let Some(other) = sources
                .iter()
                .find(|s| meets_a_page(s, &source) || meets_a_page(&source, s))
            {
                bail!(
                    "sources.toml: {:?} and {:?} are on the same host, and a page's one \
                     request (or forkcast's three) is not rate-limited against another \
                     source's — that would break the one-request-per-second-per-host \
                     rule. A second such source on a host needs a limiter shared between \
                     sources first",
                    other.id,
                    source.id
                );
            }
            sources.push(source);
        }
        Ok(Manifest { sources })
    }

    /// All sources, or just `id` — unknown ids error listing what exists.
    pub fn select(&self, id: Option<&str>) -> anyhow::Result<Vec<&Source>> {
        match id {
            None => Ok(self.sources.iter().collect()),
            Some(id) => match self.sources.iter().find(|s| s.id == id) {
                Some(source) => Ok(vec![source]),
                None => bail!(
                    "unknown source {id:?} — sources.toml defines: {}",
                    self.sources
                        .iter()
                        .map(|s| s.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            },
        }
    }
}

fn validate(raw: RawSource) -> anyhow::Result<Source> {
    let ok_id = !raw.id.is_empty()
        && raw
            .id
            .starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && raw
            .id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
    if !ok_id {
        bail!(
            "sources.toml: id {:?} must be [a-z0-9_-] and start alphanumeric \
             (it is a directory name and a doc-id prefix)",
            raw.id
        );
    }
    if !raw.url.starts_with("http") || raw.url.ends_with('/') {
        bail!(
            "sources.toml: url for {:?} must be absolute with no trailing slash, got {:?}",
            raw.id,
            raw.url
        );
    }
    if raw.tier.trim().is_empty() {
        bail!("sources.toml: tier for {:?} is empty", raw.id);
    }
    // Checked once here rather than in every other kind's arm: these two
    // describe an article page, and only a feed fetches one.
    if raw.kind != Kind::Feed {
        for (name, set) in [
            ("author_selector", raw.author_selector.is_some()),
            ("drop_selectors", raw.drop_selectors.is_some()),
        ] {
            if set {
                bail!(
                    "sources.toml: `{name}` is a feed-only field, but {:?} is kind {:?}",
                    raw.id,
                    raw.kind.name()
                );
            }
        }
    }

    let spec = match raw.kind {
        Kind::Page => {
            for (name, owner, set) in [
                ("branch", "repo- and discord_archive-only", raw.branch.is_some()),
                ("paths", "repo- and discord_archive-only", raw.paths.is_some()),
                ("file_types", "repo-only", raw.file_types.is_some()),
            ] {
                if set {
                    bail!(
                        "sources.toml: `{name}` is a {owner} field, but {:?} is kind \"page\"",
                        raw.id
                    );
                }
            }
            let doc_url = raw.doc_url.clone().ok_or_else(|| {
                anyhow::anyhow!(
                    "sources.toml: page {:?} needs `doc_url` — the rendered page a \
                     citation should link, as opposed to `url`, the Markdown file fetched",
                    raw.id
                )
            })?;
            // The document id is "<id>/<slug>": the adapter derives the slug
            // from this URL, so it must have one — asked of the same function.
            if wikipethia_fetch::page::slug(&doc_url).is_none() {
                bail!(
                    "sources.toml: doc_url for page {:?} must be an absolute URL whose \
                     last path segment is [a-z0-9_-] (it becomes the document id), got \
                     {doc_url:?}",
                    raw.id
                );
            }
            let published = raw.published.clone().ok_or_else(|| {
                anyhow::anyhow!(
                    "sources.toml: page {:?} needs `published` (YYYY-MM-DD) — every search \
                     result carries a date, and a page has no machine-readable one",
                    raw.id
                )
            })?;
            if !is_iso_date(&published) {
                bail!(
                    "sources.toml: `published` for {:?} must be a YYYY-MM-DD date, got \
                     {published:?}",
                    raw.id
                );
            }
            if raw.author.as_deref().is_some_and(|a| a.trim().is_empty()) {
                bail!("sources.toml: `author` for {:?} is empty — omit it instead", raw.id);
            }
            SourceSpec::Page {
                doc_url,
                published,
                author: raw.author.clone(),
            }
        }
        Kind::Repo => {
            for (name, owner, set) in [
                ("published", "page-only", raw.published.is_some()),
                ("author", "page- and feed-only", raw.author.is_some()),
            ] {
                if set {
                    bail!(
                        "sources.toml: `{name}` is a {owner} field, but {:?} is kind \"repo\"",
                        raw.id
                    );
                }
            }
            let branch = raw
                .branch
                .clone()
                .ok_or_else(|| anyhow::anyhow!("sources.toml: repo {:?} needs `branch`", raw.id))?;
            let paths = raw
                .paths
                .clone()
                .filter(|p| !p.is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!("sources.toml: repo {:?} needs non-empty `paths`", raw.id)
                })?;
            // A trailing slash would make the tarball filter match nothing
            // and the deletion pass then wipe the whole local mirror.
            for path in &paths {
                if path.is_empty() || path.starts_with('/') || path.ends_with('/') {
                    bail!(
                        "sources.toml: paths entry {path:?} for {:?} must be a bare \
                         repo-relative directory (no leading or trailing slash)",
                        raw.id
                    );
                }
            }
            let doc_url = raw.doc_url.clone().ok_or_else(|| {
                anyhow::anyhow!("sources.toml: repo {:?} needs `doc_url`", raw.id)
            })?;
            let placeholders =
                doc_url.contains("{stem}") as u8 + doc_url.contains("{path}") as u8;
            if placeholders != 1 {
                bail!(
                    "sources.toml: doc_url for {:?} must contain exactly one of \
                     {{stem}} or {{path}}, got {doc_url:?}",
                    raw.id
                );
            }
            // A tracking source whose doc_url names a fixed branch would
            // sync fine forever while every citation points at a ref that
            // freezes and is eventually deleted — silent, and invisible in
            // any test. The two settings only make sense together.
            if branch == wikipethia_fetch::TRACK_DEFAULT && !doc_url.contains("/blob/HEAD/") {
                bail!(
                    "sources.toml: {:?} tracks the default branch, so its doc_url must \
                     use /blob/HEAD/ — a fixed branch there would freeze every citation \
                     at the ref that was current today. Got {doc_url:?}",
                    raw.id
                );
            }
            // Defaulting to markdown keeps every pre-existing source
            // byte-identical in behavior.
            let file_types = raw.file_types.clone().unwrap_or_else(|| vec!["md".into()]);
            if file_types.is_empty() {
                bail!("sources.toml: `file_types` for {:?} must not be empty", raw.id);
            }
            for ext in &file_types {
                // A dotted or wildcarded value would silently match nothing
                // and the deletion pass would then wipe the local mirror.
                if ext.is_empty() || ext.starts_with('.') || ext.contains(['*', '/', '\\']) {
                    bail!(
                        "sources.toml: file_types entry {ext:?} for {:?} must be a bare \
                         extension without a dot, e.g. \"md\" or \"py\"",
                        raw.id
                    );
                }
            }
            SourceSpec::Repo {
                branch,
                paths,
                doc_url,
                file_types,
            }
        }
        Kind::DiscordArchive => {
            for (name, owner, set) in [
                ("doc_url", "repo- and page-only", raw.doc_url.is_some()),
                ("file_types", "repo-only", raw.file_types.is_some()),
                ("published", "page-only", raw.published.is_some()),
                ("author", "page- and feed-only", raw.author.is_some()),
            ] {
                if set {
                    bail!(
                        "sources.toml: `{name}` is a {owner} field, but {:?} is kind \
                         \"discord_archive\" — its URLs and dates come from the archive's \
                         own layout",
                        raw.id
                    );
                }
            }
            let branch = raw.branch.clone().ok_or_else(|| {
                anyhow::anyhow!("sources.toml: discord_archive {:?} needs `branch`", raw.id)
            })?;
            // No "default" here: every document's URL names the branch, and
            // HEAD is not something this kind resolves.
            if branch.trim().is_empty() || branch == wikipethia_fetch::TRACK_DEFAULT {
                bail!(
                    "sources.toml: `branch` for discord_archive {:?} must name a branch, \
                     got {branch:?}",
                    raw.id
                );
            }
            let channels = raw.paths.clone().filter(|p| !p.is_empty()).ok_or_else(|| {
                anyhow::anyhow!(
                    "sources.toml: discord_archive {:?} needs non-empty `paths` — the \
                     channel directories to ingest",
                    raw.id
                )
            })?;
            for channel in &channels {
                // A channel is one directory at the repository root, and its
                // name becomes a directory under data/ and a file under
                // state/. A slash or a dot-name would escape both.
                if channel.is_empty()
                    || channel.contains(['/', '\\'])
                    || matches!(channel.as_str(), "." | "..")
                {
                    bail!(
                        "sources.toml: paths entry {channel:?} for {:?} must be a single \
                         channel directory name, as it appears at the archive's root",
                        raw.id
                    );
                }
            }
            if let Some(dup) = channels
                .iter()
                .enumerate()
                .find_map(|(i, c)| channels[..i].contains(c).then_some(c))
            {
                bail!("sources.toml: {:?} lists channel {dup:?} twice", raw.id);
            }
            SourceSpec::DiscordArchive { branch, channels }
        }
        kind => {
            for (name, owner, set) in [
                ("branch", "repo- and discord_archive-only", raw.branch.is_some()),
                ("paths", "repo- and discord_archive-only", raw.paths.is_some()),
                ("doc_url", "repo- and page-only", raw.doc_url.is_some()),
                ("file_types", "repo-only", raw.file_types.is_some()),
                ("published", "page-only", raw.published.is_some()),
                // A forum's posts each have their own author; a feed may
                // need one stated for it.
                (
                    "author",
                    "page- and feed-only",
                    raw.author.is_some() && kind != Kind::Feed,
                ),
            ] {
                if set {
                    bail!(
                        "sources.toml: `{name}` is a {owner} field, but {:?} is kind {:?}",
                        raw.id,
                        kind.name()
                    );
                }
            }
            match kind {
                Kind::Discourse => SourceSpec::Discourse,
                Kind::Feed => {
                    let drop_selectors = raw.drop_selectors.clone().unwrap_or_default();
                    // A selector that does not parse matches nothing, and
                    // would do so silently: the byline would stay empty and
                    // the furniture would stay in the text.
                    for selector in raw.author_selector.iter().chain(&drop_selectors) {
                        if !wikipethia_fetch::html::valid_selector(selector) {
                            bail!(
                                "sources.toml: {selector:?} for {:?} is not a CSS selector \
                                 (e.g. \".byline\" or \"article > p.meta\")",
                                raw.id
                            );
                        }
                    }
                    if raw.author.as_deref().is_some_and(|a| a.trim().is_empty()) {
                        bail!("sources.toml: `author` for {:?} is empty — omit it instead", raw.id);
                    }
                    SourceSpec::Feed {
                        author_selector: raw.author_selector.clone(),
                        drop_selectors,
                        author: raw.author.clone(),
                    }
                }
                // Nothing to declare: the kind knows which files the site
                // serves, and `url` says where the site is.
                Kind::Forkcast => SourceSpec::Forkcast,
                Kind::Repo | Kind::Page | Kind::DiscordArchive => unreachable!(),
            }
        }
    };
    Ok(Source {
        id: raw.id,
        kind: raw.kind,
        url: raw.url,
        tier: raw.tier,
        spec,
    })
}

/// `YYYY-MM-DD` with a plausible month and day. Not a calendar: 02-31 passes,
/// and that is fine — the point is to refuse "March 13, 2026" and "2026-3-13",
/// which would sort and compare wrongly as `published` strings.
fn is_iso_date(text: &str) -> bool {
    let bytes = text.as_bytes();
    let digits = |range: std::ops::Range<usize>| bytes[range].iter().all(u8::is_ascii_digit);
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && digits(0..4)
        && digits(5..7)
        && digits(8..10)
        && (1..=12).contains(&text[5..7].parse::<u8>().unwrap_or(0))
        && (1..=31).contains(&text[8..10].parse::<u8>().unwrap_or(0))
}

fn host(url: &str) -> &str {
    let rest = url
        .trim_start_matches("https://")
        .trim_start_matches("http://");
    rest.split('/').next().unwrap_or(rest)
}

/// Where a source's raw files live. One definition shared by the adapter
/// constructors and the checkpoint migration, so the layout cannot drift
/// between them.
pub fn data_dir(source_id: &str) -> PathBuf {
    PathBuf::from("data").join(source_id)
}

/// The one place a manifest entry becomes a concrete adapter. New kinds add
/// a variant and an arm here.
pub fn adapter_for(source: &Source) -> Box<dyn Adapter> {
    let data_dir = data_dir(&source.id);
    match &source.spec {
        SourceSpec::Discourse => Box::new(discourse_adapter(source)),
        SourceSpec::Repo {
            branch,
            paths,
            doc_url,
            file_types,
        } => Box::new(RepoAdapter {
            source_id: source.id.clone(),
            repo_url: source.url.clone(),
            branch: branch.clone(),
            paths: paths.clone(),
            doc_url: doc_url.clone(),
            file_types: file_types.clone(),
            data_dir,
            dates: Default::default(),
        }),
        SourceSpec::Feed {
            author_selector,
            drop_selectors,
            author,
        } => Box::new(FeedAdapter {
            source_id: source.id.clone(),
            feed_url: source.url.clone(),
            data_dir,
            author_selector: author_selector.clone(),
            drop_selectors: drop_selectors.clone(),
            author: author.clone(),
        }),
        SourceSpec::Page {
            doc_url,
            published,
            author,
        } => Box::new(PageAdapter {
            source_id: source.id.clone(),
            url: source.url.clone(),
            doc_url: doc_url.clone(),
            published: published.clone(),
            author: author.clone(),
            data_dir,
        }),
        SourceSpec::DiscordArchive { branch, channels } => Box::new(DiscordArchiveAdapter {
            source_id: source.id.clone(),
            repo_url: source.url.clone(),
            branch: branch.clone(),
            channels: channels.clone(),
            data_dir,
        }),
        SourceSpec::Forkcast => Box::new(ForkcastAdapter {
            source_id: source.id.clone(),
            base_url: source.url.clone(),
            data_dir,
        }),
    }
}

/// Also used directly by `sync --topic`, which needs the concrete type for
/// its Discourse-only `sync_topic` — one constructor so the data layout
/// can never drift between the two call sites.
pub fn discourse_adapter(source: &Source) -> DiscourseAdapter {
    DiscourseAdapter {
        source_id: source.id.clone(),
        base_url: source.url.clone(),
        data_dir: data_dir(&source.id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"
        [[sources]]
        id = "ethresearch"
        kind = "discourse"
        url = "https://ethresear.ch"
        tier = "research"

        [[sources]]
        id = "ethmagicians"
        kind = "discourse"
        url = "https://ethereum-magicians.org"
        tier = "standards"

        [[sources]]
        id = "eips"
        kind = "repo"
        url = "https://github.com/ethereum/EIPs"
        branch = "master"
        paths = ["EIPS"]
        doc_url = "https://eips.ethereum.org/EIPS/{stem}"
        tier = "spec"

        [[sources]]
        id = "consensusspecs"
        kind = "repo"
        url = "https://github.com/ethereum/consensus-specs"
        branch = "master"
        paths = ["specs"]
        doc_url = "https://github.com/ethereum/consensus-specs/blob/master/{path}"
        tier = "spec"

        [[sources]]
        id = "vitalik"
        kind = "feed"
        url = "https://vitalik.eth.limo/feed.xml"
        tier = "blog"
    "#;

    #[test]
    fn parses_all_three_kinds_and_repos_may_share_a_host() {
        let manifest = Manifest::parse(GOOD).unwrap();
        assert_eq!(manifest.sources.len(), 5);
        // Two repo sources on github.com are legal.
        assert!(matches!(manifest.sources[2].spec, SourceSpec::Repo { .. }));
        assert!(matches!(manifest.sources[3].spec, SourceSpec::Repo { .. }));
        assert!(matches!(manifest.sources[4].spec, SourceSpec::Feed { .. }));
    }

    #[test]
    fn select_returns_all_or_one_and_names_valid_ids_on_miss() {
        let manifest = Manifest::parse(GOOD).unwrap();
        assert_eq!(manifest.select(None).unwrap().len(), 5);
        assert_eq!(manifest.select(Some("eips")).unwrap()[0].id, "eips");
        let err = manifest.select(Some("nope")).unwrap_err().to_string();
        assert!(err.contains("ethresearch"), "{err}");
    }

    #[test]
    fn crawling_kinds_still_reject_shared_hosts() {
        let two_feeds = r#"
            [[sources]]
            id = "a"
            kind = "feed"
            url = "https://example.org/a.xml"
            tier = "blog"

            [[sources]]
            id = "b"
            kind = "feed"
            url = "https://example.org/b.xml"
            tier = "blog"
        "#;
        let err = Manifest::parse(two_feeds).unwrap_err().to_string();
        assert!(err.contains("shares a host"), "{err}");
    }

    #[test]
    fn tracking_sources_must_use_a_head_doc_url() {
        let toml = |branch: &str, doc_url: &str| {
            format!(
                "[[sources]]\nid = \"x\"\nkind = \"repo\"\n\
                 url = \"https://github.com/o/r\"\nbranch = \"{branch}\"\n\
                 paths = [\"src\"]\ndoc_url = \"{doc_url}\"\ntier = \"spec\"\n"
            )
        };
        // A tracking source whose doc_url pins a branch would sync green
        // forever while every citation froze at today's ref.
        assert!(
            Manifest::parse(&toml("default", "https://github.com/o/r/blob/forks/x/{path}")).is_err()
        );
        assert!(
            Manifest::parse(&toml("default", "https://github.com/o/r/blob/HEAD/{path}")).is_ok()
        );
        // Pinned sources are unaffected — they may name any ref.
        assert!(
            Manifest::parse(&toml("master", "https://github.com/o/r/blob/master/{path}")).is_ok()
        );
    }

    #[test]
    fn rejects_bad_manifests() {
        let dup_id = GOOD.replace("id = \"consensusspecs\"", "id = \"eips\"");
        assert!(Manifest::parse(&dup_id).unwrap_err().to_string().contains("duplicate source id"));

        let dup_url = GOOD.replace(
            "url = \"https://github.com/ethereum/consensus-specs\"",
            "url = \"https://github.com/ethereum/EIPs\"",
        );
        assert!(Manifest::parse(&dup_url).unwrap_err().to_string().contains("duplicate source url"));

        // Unknown kind.
        assert!(Manifest::parse(&GOOD.replace("\"feed\"", "\"rss\"")).is_err());

        // A field a discourse source has no use for.
        let stray = GOOD.replace(
            "url = \"https://ethresear.ch\"",
            "url = \"https://ethresear.ch\"\nbranch = \"main\"",
        );
        assert!(
            Manifest::parse(&stray)
                .unwrap_err()
                .to_string()
                .contains("repo- and discord_archive-only")
        );

        // Repo missing its fields.
        let no_branch = GOOD.replace("branch = \"master\"\n        paths = [\"EIPS\"]", "paths = [\"EIPS\"]");
        assert!(Manifest::parse(&no_branch).unwrap_err().to_string().contains("needs `branch`"));

        // doc_url without a placeholder.
        let no_ph = GOOD.replace("https://eips.ethereum.org/EIPS/{stem}", "https://eips.ethereum.org/EIPS/x");
        assert!(Manifest::parse(&no_ph).unwrap_err().to_string().contains("exactly one"));

        // Bad id charset.
        let slash = GOOD.replace("\"ethmagicians\"", "\"eth/magicians\"");
        assert!(Manifest::parse(&slash).unwrap_err().to_string().contains("a-z0-9"));
    }

    const PAGE: &str = r#"
        [[sources]]
        id = "efmandate"
        kind = "page"
        url = "https://ethereum.org/content/foundation/mandate/index.md"
        doc_url = "https://ethereum.org/foundation/mandate/"
        published = "2026-03-13"
        author = "Ethereum Foundation"
        tier = "foundation"
    "#;

    #[test]
    fn a_page_source_parses_and_builds_its_adapter() {
        let manifest = Manifest::parse(PAGE).unwrap();
        let source = &manifest.sources[0];
        assert_eq!(source.kind, Kind::Page);
        let SourceSpec::Page { doc_url, published, author } = &source.spec else {
            panic!("not a page: {:?}", source.spec);
        };
        assert_eq!(doc_url, "https://ethereum.org/foundation/mandate/");
        assert_eq!(published, "2026-03-13");
        assert_eq!(author.as_deref(), Some("Ethereum Foundation"));
        let _ = adapter_for(source);
        assert!(!Kind::Page.crawls());
        // What a reader is shown is the page, not the Markdown endpoint.
        assert_eq!(source.public_url(), "https://ethereum.org/foundation/mandate/");
        assert_eq!(Manifest::parse(GOOD).unwrap().sources[0].public_url(), "https://ethresear.ch");
        // The author is optional.
        assert!(Manifest::parse(&PAGE.replace("author = \"Ethereum Foundation\"", "")).is_ok());
    }

    /// Every search result carries a date and a citable URL, and a page can
    /// supply neither by itself — so the manifest has to, in a usable form.
    #[test]
    fn a_page_must_declare_its_date_and_its_citable_url() {
        let err = |text: String| Manifest::parse(&text).unwrap_err().to_string();

        let no_date = err(PAGE.replace("published = \"2026-03-13\"", ""));
        assert!(no_date.contains("needs `published`"), "{no_date}");
        for bad in ["March 13, 2026", "2026-3-13", "2026-13-01", "2026-03-13T00:00:00Z"] {
            let msg = err(PAGE.replace("2026-03-13", bad));
            assert!(msg.contains("YYYY-MM-DD"), "{bad}: {msg}");
        }

        let no_url = err(PAGE.replace(
            "doc_url = \"https://ethereum.org/foundation/mandate/\"",
            "",
        ));
        assert!(no_url.contains("needs `doc_url`"), "{no_url}");
        // The last path segment becomes the document id.
        for bad in ["https://ethereum.org/", "https://ethereum.org", "https://x.org/a/Mandate.html"] {
            let msg = err(PAGE.replace("https://ethereum.org/foundation/mandate/", bad));
            assert!(msg.contains("last path segment"), "{bad}: {msg}");
        }

        let stray = err(PAGE.replace("tier = ", "branch = \"main\"\n        tier = "));
        assert!(stray.contains("repo- and discord_archive-only"), "{stray}");
        // And the page's own fields mean nothing to the other kinds.
        let on_feed = err(GOOD.replace(
            "url = \"https://vitalik.eth.limo/feed.xml\"",
            "url = \"https://vitalik.eth.limo/feed.xml\"\n        published = \"2026-03-13\"",
        ));
        assert!(on_feed.contains("page-only"), "{on_feed}");
        let on_repo = err(GOOD.replace(
            "paths = [\"EIPS\"]",
            "paths = [\"EIPS\"]\n        author = \"someone\"",
        ));
        assert!(on_repo.contains("page- and feed-only"), "{on_repo}");
    }

    /// A page's request comes from a fresh client that nothing throttles,
    /// so it must be the only rate-bound thing on its host. Repos are
    /// exempt as they always were.
    #[test]
    fn a_page_must_have_its_host_to_itself() {
        let err = |text: String| Manifest::parse(&text).unwrap_err().to_string();
        let second_page = PAGE.replace("id = \"efmandate\"", "id = \"other\"").replace(
            "content/foundation/mandate/index.md",
            "content/whitepaper/index.md",
        );
        let two_pages = err(format!("{PAGE}{second_page}"));
        assert!(two_pages.contains("same host"), "{two_pages}");
        assert!(two_pages.contains("\"efmandate\"") && two_pages.contains("\"other\""), "{two_pages}");

        let feed = r#"
            [[sources]]
            id = "orgblog"
            kind = "feed"
            url = "https://ethereum.org/feed.xml"
            tier = "blog"
        "#;
        // Whichever is declared first.
        assert!(err(format!("{PAGE}{feed}")).contains("same host"));
        assert!(err(format!("{feed}{PAGE}")).contains("same host"));

        // A page beside sources on other hosts, repos included, is fine.
        assert_eq!(Manifest::parse(&format!("{GOOD}{PAGE}")).unwrap().sources.len(), 6);
    }

    /// A feed may say where its pages keep the byline and which elements
    /// are furniture. Only a feed fetches an article page, and a selector
    /// that does not parse would match nothing without a word.
    #[test]
    fn a_feed_may_name_its_byline_and_its_page_furniture() {
        let with = GOOD.replace(
            "url = \"https://vitalik.eth.limo/feed.xml\"",
            "url = \"https://vitalik.eth.limo/feed.xml\"\nauthor_selector = \".byline\"\ndrop_selectors = [\".crumb\", \"article > p.meta\"]",
        );
        let manifest = Manifest::parse(&with).unwrap();
        let SourceSpec::Feed { author_selector, drop_selectors, author } = &manifest.sources[4].spec else {
            panic!("not a feed: {:?}", manifest.sources[4].spec);
        };
        assert_eq!(author_selector.as_deref(), Some(".byline"));
        assert_eq!(drop_selectors, &[".crumb", "article > p.meta"]);
        assert!(author.is_none());
        let _ = adapter_for(&manifest.sources[4]);
        // Both are optional: the feeds that predate them set neither.
        let SourceSpec::Feed { author_selector, drop_selectors, author } =
            &Manifest::parse(GOOD).unwrap().sources[4].spec
        else {
            panic!("not a feed");
        };
        assert!(author_selector.is_none() && drop_selectors.is_empty() && author.is_none());

        // One person's blog may simply say who writes it. A forum may not:
        // its posts each carry their own author.
        let fixed = GOOD.replace(
            "url = \"https://vitalik.eth.limo/feed.xml\"",
            "url = \"https://vitalik.eth.limo/feed.xml\"\nauthor = \"Vitalik Buterin\"",
        );
        let SourceSpec::Feed { author, .. } = &Manifest::parse(&fixed).unwrap().sources[4].spec else {
            panic!("not a feed");
        };
        assert_eq!(author.as_deref(), Some("Vitalik Buterin"));
        let blank = Manifest::parse(&fixed.replace("\"Vitalik Buterin\"", "\" \"")).unwrap_err();
        assert!(blank.to_string().contains("is empty"), "{blank}");
        let on_forum_author = Manifest::parse(&GOOD.replace(
            "url = \"https://ethresear.ch\"",
            "url = \"https://ethresear.ch\"\nauthor = \"someone\"",
        ))
        .unwrap_err();
        assert!(on_forum_author.to_string().contains("page- and feed-only"), "{on_forum_author}");

        let err = |text: String| Manifest::parse(&text).unwrap_err().to_string();
        let bad = err(with.replace("\".byline\"", "\"[[\""));
        assert!(bad.contains("is not a CSS selector"), "{bad}");
        let blank = err(with.replace("\".crumb\"", "\" \""));
        assert!(blank.contains("is not a CSS selector"), "{blank}");
        // On a kind that fetches no article page they mean nothing.
        let on_forum = err(GOOD.replace(
            "url = \"https://ethresear.ch\"",
            "url = \"https://ethresear.ch\"\nauthor_selector = \".byline\"",
        ));
        assert!(on_forum.contains("feed-only"), "{on_forum}");
        let on_repo = err(GOOD.replace(
            "url = \"https://github.com/ethereum/EIPs\"",
            "url = \"https://github.com/ethereum/EIPs\"\ndrop_selectors = [\".x\"]",
        ));
        assert!(on_repo.contains("feed-only"), "{on_repo}");
    }

    /// The manifest that ships, read by the code that ships. A setting this
    /// binary does not know fails here rather than at the next `update`.
    #[test]
    fn the_committed_manifest_parses() {
        let manifest = Manifest::parse(include_str!("../../sources.toml")).unwrap();
        for source in &manifest.sources {
            let _ = adapter_for(source);
        }
    }

    /// The selectors in the committed entry, against the three page layouts
    /// that site uses — not copies of them in a test, which would go on
    /// passing after the manifest changed.
    #[test]
    fn the_committed_feed_selectors_find_every_byline() {
        let manifest = Manifest::parse(include_str!("../../sources.toml")).unwrap();
        let source = manifest.sources.iter().find(|s| s.id == "ethlabs").unwrap();
        let adapter = adapter_for(source);
        let parse = |html: &str| {
            let wrapper = serde_json::json!({
                "title": "T", "url": "https://ethlabs.org/writings/x.html",
                "published": "2026-09-17T00:00:00Z", "author": null, "html": html,
            });
            adapter.parse(&wrapper).unwrap().remove(0)
        };
        for (html, author) in [
            (include_str!("../../wikipethia-fetch/tests/fixtures/post_ethlabs.html"), "Binji"),
            (
                include_str!("../../wikipethia-fetch/tests/fixtures/post_ethlabs_coauthored.html"),
                "Barnabé Monnot, Binji",
            ),
            (include_str!("../../wikipethia-fetch/tests/fixtures/post_ethlabs_byline.html"), "Ethlabs"),
        ] {
            let doc = parse(html);
            assert_eq!(doc.author.as_deref(), Some(author));
            assert!(doc.content.starts_with("# "), "starts at the title: {:?}", doc.content);
            for furniture in ["All writings", "Read the original", "published as"] {
                assert!(!doc.content.contains(furniture), "{furniture:?} survived for {author}");
            }
        }
    }

    /// The two older blogs, by the same route: the committed entries against
    /// real pages. One states its author in a line beside the article; the
    /// other states it nowhere, so the manifest does.
    #[test]
    fn the_committed_blog_entries_give_their_posts_an_author() {
        let manifest = Manifest::parse(include_str!("../../sources.toml")).unwrap();
        let author_of = |id: &str, html: &str| {
            let source = manifest.sources.iter().find(|s| s.id == id).unwrap();
            let wrapper = serde_json::json!({
                "title": "T", "url": "https://example.org/a/b.html",
                "published": "2021-12-02T00:00:00Z", "author": null, "html": html,
            });
            adapter_for(source).parse(&wrapper).unwrap().remove(0).author
        };
        assert_eq!(
            author_of("efblog", include_str!("../../wikipethia-fetch/tests/fixtures/post_efblog.html"))
                .as_deref(),
            Some("Guillaume Ballet and Dankrad Feist")
        );
        // 75 posts carry a subtitle heading before the byline line.
        assert_eq!(
            author_of(
                "efblog",
                include_str!("../../wikipethia-fetch/tests/fixtures/post_efblog_subtitle.html")
            )
            .as_deref(),
            Some("Péter Szilágyi")
        );
        assert_eq!(
            author_of("vitalik", include_str!("../../wikipethia-fetch/tests/fixtures/post_vitalik.html"))
                .as_deref(),
            Some("Vitalik Buterin")
        );
    }

    const ARCHIVE: &str = r#"
        [[sources]]
        id = "ethrnd"
        kind = "discord_archive"
        url = "https://github.com/ethereum/eth-rnd-archive"
        branch = "master"
        paths = ["pq-el", "pq-cl"]
        tier = "chat"
    "#;

    #[test]
    fn a_discord_archive_parses_and_builds_its_adapter() {
        let manifest = Manifest::parse(ARCHIVE).unwrap();
        let source = &manifest.sources[0];
        assert_eq!(source.kind, Kind::DiscordArchive);
        let SourceSpec::DiscordArchive { branch, channels } = &source.spec else {
            panic!("not a discord archive: {:?}", source.spec);
        };
        assert_eq!(branch, "master");
        assert_eq!(channels, &["pq-el", "pq-cl"]);
        let _ = adapter_for(source);
        assert_eq!(source.public_url(), "https://github.com/ethereum/eth-rnd-archive");
        // A request per day file is a crawl. It still sits beside the repo
        // sources on github.com, which are exempt from the host rule.
        assert!(Kind::DiscordArchive.crawls());
        assert_eq!(Manifest::parse(&format!("{GOOD}{ARCHIVE}")).unwrap().sources.len(), 6);
    }

    /// The archive is declared at github.com and crawled at
    /// raw.githubusercontent.com. The host rule has to be about the second.
    #[test]
    fn a_discord_archive_claims_the_host_it_actually_crawls() {
        let err = |text: String| Manifest::parse(&text).unwrap_err().to_string();
        let raw_page = PAGE.replace(
            "https://ethereum.org/content/foundation/mandate/index.md",
            "https://raw.githubusercontent.com/ethereum/ethereum-org-website/dev/mandate.md",
        );
        // Alone, such a page is fine; beside the archive, in either order, it is not.
        assert!(Manifest::parse(&raw_page).is_ok());
        let msg = err(format!("{ARCHIVE}{raw_page}"));
        assert!(msg.contains("same host"), "{msg}");
        let msg = err(format!("{raw_page}{ARCHIVE}"));
        assert!(msg.contains("same host"), "{msg}");
        // A page on github.com itself does not meet the crawl.
        let github_page = PAGE.replace(
            "https://ethereum.org/content/foundation/mandate/index.md",
            "https://github.com/ethereum/pm/blob/master/README.md",
        );
        assert!(Manifest::parse(&format!("{ARCHIVE}{github_page}")).is_ok());

        // Two archives would be two crawls of one host.
        let second = ARCHIVE
            .replace("\"ethrnd\"", "\"other\"")
            .replace("eth-rnd-archive", "another-archive");
        let msg = err(format!("{ARCHIVE}{second}"));
        assert!(msg.contains("shares a host"), "{msg}");
    }

    /// `paths` means channel directories here, and each name becomes a
    /// directory under data/ — so it has to be exactly one path segment.
    #[test]
    fn a_discord_archive_must_name_its_branch_and_its_channels() {
        let err = |text: String| Manifest::parse(&text).unwrap_err().to_string();

        let no_branch = err(ARCHIVE.replace("branch = \"master\"", ""));
        assert!(no_branch.contains("needs `branch`"), "{no_branch}");
        // Every document's URL names the branch; HEAD is not resolved here.
        let tracking = err(ARCHIVE.replace("\"master\"", "\"default\""));
        assert!(tracking.contains("must name a branch"), "{tracking}");

        let channels = "paths = [\"pq-el\", \"pq-cl\"]";
        let none = err(ARCHIVE.replace(channels, "paths = []"));
        assert!(none.contains("non-empty `paths`"), "{none}");
        for bad in ["pq-el/_threads", "..", ""] {
            let msg = err(ARCHIVE.replace(channels, &format!("paths = [{bad:?}]")));
            assert!(msg.contains("single channel directory"), "{bad}: {msg}");
        }
        let twice = err(ARCHIVE.replace(channels, "paths = [\"pq-el\", \"pq-el\"]"));
        assert!(twice.contains("twice"), "{twice}");

        // Its URLs and dates come from the archive's layout, not the manifest.
        let doc_url = err(ARCHIVE.replace("tier = ", "doc_url = \"https://x.org/{path}\"\n        tier = "));
        assert!(doc_url.contains("repo- and page-only"), "{doc_url}");
        let dated = err(ARCHIVE.replace("tier = ", "published = \"2026-12-09\"\n        tier = "));
        assert!(dated.contains("page-only"), "{dated}");
    }

    const FORKCAST: &str = r#"
        [[sources]]
        id = "forkcast"
        kind = "forkcast"
        url = "https://forkcast.org"
        tier = "process"
    "#;

    #[test]
    fn a_forkcast_source_parses_and_builds_its_adapter() {
        let manifest = Manifest::parse(FORKCAST).unwrap();
        let source = &manifest.sources[0];
        assert_eq!(source.kind, Kind::Forkcast);
        assert!(matches!(source.spec, SourceSpec::Forkcast));
        let _ = adapter_for(source);
        assert_eq!(source.public_url(), "https://forkcast.org");
        // Three requests a sync, however much the site holds: not a crawl.
        assert!(!Kind::Forkcast.crawls());
        assert_eq!(Manifest::parse(&format!("{GOOD}{FORKCAST}")).unwrap().sources.len(), 6);
    }

    /// Its three requests are paced against each other and nothing else, so
    /// — like a page — it shares its host with no source whose requests
    /// could land beside them: the site's own feed, a page from it, a second
    /// tracker. A repo elsewhere is no concern of this rule.
    #[test]
    fn a_forkcast_source_must_have_its_host_to_itself() {
        let err = |text: String| Manifest::parse(&text).unwrap_err().to_string();
        let feed = r#"
            [[sources]]
            id = "forkcast-feed"
            kind = "feed"
            url = "https://forkcast.org/feed.xml"
            tier = "process"
        "#;
        let page = r#"
            [[sources]]
            id = "forkcast-about"
            kind = "page"
            url = "https://forkcast.org/about.md"
            doc_url = "https://forkcast.org/about"
            published = "2026-12-10"
            tier = "process"
        "#;
        for other in [feed, page] {
            for text in [format!("{FORKCAST}{other}"), format!("{other}{FORKCAST}")] {
                let msg = err(text);
                assert!(msg.contains("same host"), "{msg}");
                assert!(msg.contains("forkcast"), "{msg}");
            }
        }
        Manifest::parse(&format!("{GOOD}{FORKCAST}")).unwrap();
    }

    /// The kind knows which files the site serves, so there is nothing to
    /// declare — and a field borrowed from another kind would be read by
    /// nobody, which is worse said late than now.
    #[test]
    fn a_forkcast_source_declares_nothing_but_its_url() {
        let err = |text: String| Manifest::parse(&text).unwrap_err().to_string();
        for (field, owner) in [
            ("branch = \"main\"", "repo- and discord_archive-only"),
            ("paths = [\"public\"]", "repo- and discord_archive-only"),
            ("doc_url = \"https://forkcast.org/{path}\"", "repo- and page-only"),
            ("file_types = [\"json\"]", "repo-only"),
            ("published = \"2026-12-10\"", "page-only"),
            ("author = \"Forkcast\"", "page- and feed-only"),
            ("author_selector = \".byline\"", "feed-only"),
            ("drop_selectors = [\".crumb\"]", "feed-only"),
        ] {
            let msg = err(FORKCAST.replace("tier = ", &format!("{field}\n        tier = ")));
            assert!(msg.contains(owner), "{field}: {msg}");
            assert!(msg.contains("forkcast"), "{field}: {msg}");
        }
    }

    #[test]
    fn adapter_for_builds_all_kinds() {
        let manifest = Manifest::parse(GOOD).unwrap();
        for source in &manifest.sources {
            // Smoke: construction succeeds; parse is exercised per adapter
            // in wikipethia-fetch's own tests.
            let _ = adapter_for(source);
        }
        let topic = serde_json::json!({
            "id": 1, "title": "T", "post_stream": { "stream": [5], "posts": [
                { "id": 5, "post_type": 1, "post_number": 1, "username": "a",
                  "created_at": "2020-01-01T00:00:00Z", "raw": "hi" }
            ]}
        });
        let docs = adapter_for(&manifest.sources[1]).parse(&topic).unwrap();
        assert_eq!(docs[0].id, "ethmagicians/post/5");
    }
}
