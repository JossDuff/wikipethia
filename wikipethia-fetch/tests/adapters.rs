//! Offline tests of the repo, feed, page, Discord-archive and Forkcast adapters: tarball
//! unpack + filtering, change detection, deletion pass, commit-feed dates, RSS
//! walk, per-file listing sync, and the parse paths. A fake Fetcher serves committed fixtures — no network, no
//! git binary, anywhere.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::rc::Rc;

use wikipethia_fetch::{
    Adapter, DiscordArchiveAdapter, FeedAdapter, FetchError, Fetcher, ForkcastAdapter, PageAdapter,
    RepoAdapter, SyncIntent, SyncState,
};
use serde_json::Value;

/// A plain sync: no cap, no widening, no forced refetch. What the CLI passes
/// for `corpus sync` with no flags.
fn everything() -> SyncIntent {
    SyncIntent::default()
}

fn fixture_bytes(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    fs::read(&path).expect("fixture exists")
}

fn fixture_text(name: &str) -> String {
    String::from_utf8(fixture_bytes(name)).expect("fixture is utf-8")
}

/// Serves canned text/bytes responses by exact URL, recording requests.
#[derive(Default)]
struct FakeWeb {
    texts: HashMap<String, String>,
    bytes: HashMap<String, Vec<u8>>,
    requests: Rc<RefCell<Vec<String>>>,
}

impl Fetcher for FakeWeb {
    fn get_json(&mut self, url: &str) -> Result<Value, FetchError> {
        Err(FetchError::Shape(format!("unexpected get_json({url})")))
    }

    fn get_text(&mut self, url: &str) -> Result<String, FetchError> {
        self.requests.borrow_mut().push(url.to_string());
        self.texts
            .get(url)
            .cloned()
            .ok_or_else(|| FetchError::Shape(format!("no text fixture for {url}")))
    }

    fn get_bytes(&mut self, url: &str) -> Result<Vec<u8>, FetchError> {
        self.requests.borrow_mut().push(url.to_string());
        self.bytes
            .get(url)
            .cloned()
            .ok_or_else(|| FetchError::Shape(format!("no bytes fixture for {url}")))
    }
}

const TARBALL: &str = "https://codeload.github.com/ethereum/testrepo/tar.gz/refs/heads/master";
const SPEC_ATOM: &str =
    "https://github.com/ethereum/testrepo/commits/master/specs/phase0/beacon-chain.md.atom";

fn repo_adapter(data_dir: &Path, paths: &[&str]) -> RepoAdapter {
    RepoAdapter {
        source_id: "testrepo".into(),
        repo_url: "https://github.com/ethereum/testrepo".into(),
        branch: "master".into(),
        paths: paths.iter().map(|s| s.to_string()).collect(),
        doc_url: "https://example.org/{path}".into(),
        file_types: vec!["md".into()],
        data_dir: data_dir.to_path_buf(),
        dates: Default::default(),
    }
}

fn repo_web() -> (FakeWeb, Rc<RefCell<Vec<String>>>) {
    let mut web = FakeWeb::default();
    web.bytes.insert(TARBALL.into(), fixture_bytes("repo.tar.gz"));
    web.texts.insert(SPEC_ATOM.into(), fixture_text("commits.atom"));
    let requests = Rc::clone(&web.requests);
    (web, requests)
}

/// The branch's own commit feed, which sync reads to learn the head commit.
const BRANCH_ATOM: &str = "https://github.com/ethereum/testrepo/commits/master.atom";

/// [`repo_web`] that also answers the head-commit lookup, so the
/// unchanged-repo shortcut is reachable. Most tests deliberately leave it
/// out — an unanswerable lookup means "head unknown", which falls through to
/// the full tarball path and keeps those tests about what they were about.
fn repo_web_with_head() -> (FakeWeb, Rc<RefCell<Vec<String>>>) {
    let (mut web, requests) = repo_web();
    web.texts
        .insert(BRANCH_ATOM.into(), fixture_text("commits.atom"));
    (web, requests)
}

fn tarball_requested(requests: &Rc<RefCell<Vec<String>>>) -> bool {
    requests.borrow().iter().any(|u| u == TARBALL)
}

#[test]
fn repo_sync_unpacks_filters_and_dates() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = repo_adapter(dir.path(), &["EIPS", "specs"]);
    let (mut web, requests) = repo_web();

    let (stats, _) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    assert_eq!(stats.fetched, 2, "two wanted .md files in the tarball");

    // Prefix stripped, paths filter applied: README.md and the .svg are out.
    assert!(dir.path().join("files/EIPS/eip-1.md").exists());
    assert!(dir.path().join("files/specs/phase0/beacon-chain.md").exists());
    assert!(!dir.path().join("files/README.md").exists());
    assert!(!dir.path().join("files/EIPS/assets/diagram.svg").exists());

    // The dates pass hit only the frontmatter-less file.
    // Count the per-FILE commit feed specifically: sync also reads the
    // branch's own feed to learn its head commit, and that is not a date fetch.
    let atom_hits = requests.borrow().iter().filter(|u| *u == SPEC_ATOM).count();
    assert_eq!(atom_hits, 1);
    let dates = fs::read_to_string(dir.path().join("dates.json")).unwrap();
    assert!(dates.contains("2026-03-14T09:30:00Z"), "{dates}");

    // Resync: byte-identical files are skipped, no atom refetch.
    let (mut web2, requests2) = repo_web();
    let (stats, _) = adapter.sync(&mut web2, &everything(), &SyncState::default()).unwrap();
    assert_eq!(stats.fetched, 0);
    assert_eq!(stats.skipped, 2);
    assert!(requests2.borrow().iter().all(|u| *u != SPEC_ATOM));
}

#[test]
fn repo_sync_prunes_files_removed_upstream() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = repo_adapter(dir.path(), &["EIPS", "specs"]);
    let (mut web, _) = repo_web();
    adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();

    // A file that exists locally but not in the (next) tarball disappears.
    let stray = dir.path().join("files/EIPS/eip-9999.md");
    fs::write(&stray, "---\neip: 9999\ncreated: 2020-01-01\n---\ngone").unwrap();
    let (mut web2, _) = repo_web();
    adapter.sync(&mut web2, &everything(), &SyncState::default()).unwrap();
    assert!(!stray.exists(), "upstream-removed file must be pruned");
}

#[test]
fn a_tarball_matching_nothing_refuses_to_wipe_the_local_mirror() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = repo_adapter(dir.path(), &["EIPS", "specs"]);
    let (mut web, _) = repo_web();
    adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    assert!(dir.path().join("files/EIPS/eip-1.md").exists());

    // Upstream restructures under the SAME configured paths: the new
    // tarball has no EIPS/ or specs/ at all. execution-specs has already
    // done exactly this once (src/ethereum/<fork> → src/ethereum/forks/
    // <fork>), and with branch = "default" it can happen without anyone
    // editing sources.toml. Pruning here would silently delete the source.
    let mut web2 = FakeWeb::default();
    web2.bytes
        .insert(TARBALL.into(), fixture_bytes("repo_restructured.tar.gz"));
    let err = adapter.sync(&mut web2, &everything(), &SyncState::default()).unwrap_err();
    let msg = format!("{err}");
    assert!(msg.contains("matched 0 files"), "{msg}");
    assert!(msg.contains("paths"), "error must point at the likely cause: {msg}");

    // Nothing was deleted, and dates.json survived.
    assert!(dir.path().join("files/EIPS/eip-1.md").exists());
    assert!(dir.path().join("files/specs/phase0/beacon-chain.md").exists());
    assert!(dir.path().join("dates.json").exists());
}

#[test]
fn repo_parse_frontmatter_and_spec_paths() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = repo_adapter(dir.path(), &["EIPS", "specs"]);
    let (mut web, _) = repo_web();
    adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();

    // EIP path: everything from frontmatter.
    let docs = adapter
        .parse_file(&dir.path().join("files/EIPS/eip-1.md"))
        .unwrap();
    assert_eq!(docs.len(), 1);
    let eip = &docs[0];
    assert_eq!(eip.id, "testrepo/eip-1");
    assert_eq!(eip.title, "EIP-1: EIP Purpose and Guidelines");
    assert_eq!(eip.author.as_deref(), Some("Martin Becze <mb@ethereum.org>"));
    assert_eq!(eip.published, "2015-10-27T00:00:00Z");
    assert_eq!(eip.url, "https://example.org/EIPS/eip-1.md");
    assert!(eip.content.contains("EIP stands for"));
    assert!(!eip.content.contains("created:"), "frontmatter must not leak");
    let tags = eip.meta["tags"].as_array().unwrap();
    assert!(tags.iter().any(|t| t == "Living"));

    // Spec path: H1 title, dates.json date, no author.
    let docs = adapter
        .parse_file(&dir.path().join("files/specs/phase0/beacon-chain.md"))
        .unwrap();
    let spec = &docs[0];
    assert_eq!(spec.id, "testrepo/specs/phase0/beacon-chain");
    assert_eq!(spec.title, "Phase 0 -- The Beacon Chain");
    assert_eq!(spec.author, None);
    assert_eq!(spec.published, "2026-03-14T09:30:00Z");
    assert!(spec.content.contains("is_active_validator"));
}

#[test]
fn repo_raw_files_walks_recursively_sorted() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = repo_adapter(dir.path(), &["EIPS", "specs"]);
    let (mut web, _) = repo_web();
    adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    let names: Vec<String> = adapter
        .raw_files()
        .unwrap()
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 2);
    assert!(names[0].ends_with("EIPS/eip-1.md"));
    assert!(names[1].ends_with("specs/phase0/beacon-chain.md"));
}

fn feed_adapter(data_dir: &Path, source_id: &str, feed_url: &str) -> FeedAdapter {
    FeedAdapter {
        source_id: source_id.into(),
        feed_url: feed_url.into(),
        data_dir: data_dir.to_path_buf(),
        author_selector: None,
        drop_selectors: Vec::new(),
        author: None,
    }
}

#[test]
fn feed_sync_fetches_posts_and_checkpoints() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = feed_adapter(dir.path(), "vitalik", "https://vitalik.eth.limo/feed.xml");
    let mut web = FakeWeb::default();
    web.texts.insert(
        "https://vitalik.eth.limo/feed.xml".into(),
        fixture_text("feed_vitalik.xml"),
    );
    let post = fixture_text("post_vitalik.html");
    web.texts.insert(
        "https://vitalik.eth.limo/general/2026/07/28/obfuscation_part_ii_diamond_io.html".into(),
        post.clone(),
    );
    web.texts
        .insert("https://vitalik.eth.limo/general/2026/05/18/fv.html".into(), post);
    let requests = Rc::clone(&web.requests);

    let (stats, _) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    assert_eq!(stats.fetched, 2);
    assert!(dir.path().join("feed.xml").exists());
    assert!(dir.path().join("posts/general-2026-05-18-fv.json").exists());

    // Rerun: the pages ARE refetched — a feed whose descriptions are teasers
    // offers no timestamp to compare, so the article itself is the only thing
    // that can say whether it changed. What must not happen is a write.
    requests.borrow_mut().clear();
    let before = fs::metadata(dir.path().join("posts/general-2026-05-18-fv.json"))
        .unwrap()
        .modified()
        .unwrap();
    let (stats, _) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    assert_eq!(stats.fetched, 0);
    assert_eq!(stats.updated, 0);
    assert_eq!(stats.skipped, 2);
    assert_eq!(requests.borrow().len(), 3, "feed plus both articles");
    let after = fs::metadata(dir.path().join("posts/general-2026-05-18-fv.json"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(before, after, "an unchanged article must not be rewritten");
}

#[test]
fn feed_sync_picks_up_an_article_edited_after_publication() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = feed_adapter(dir.path(), "vitalik", "https://vitalik.eth.limo/feed.xml");
    const FV: &str = "https://vitalik.eth.limo/general/2026/05/18/fv.html";
    const OBFUSCATION: &str =
        "https://vitalik.eth.limo/general/2026/07/28/obfuscation_part_ii_diamond_io.html";

    let mut web = FakeWeb::default();
    web.texts.insert(
        "https://vitalik.eth.limo/feed.xml".into(),
        fixture_text("feed_vitalik.xml"),
    );
    let post = fixture_text("post_vitalik.html");
    web.texts.insert(OBFUSCATION.into(), post.clone());
    web.texts.insert(FV.into(), post.clone());
    adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();

    // The author fixes a typo. Nothing in the feed changes: no per-item
    // timestamp exists to move, and the file is still right there on disk —
    // which is exactly why presence-means-done froze corrections out.
    web.texts
        .insert(FV.into(), post.replace("Provers are slow", "Provers are fast"));
    let (stats, _) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    assert_eq!(stats.updated, 1, "the edited article");
    assert_eq!(stats.skipped, 1, "the untouched one");
    assert_eq!(stats.fetched, 0, "neither article is new");

    let docs = adapter
        .parse_file(&dir.path().join("posts/general-2026-05-18-fv.json"))
        .unwrap();
    assert!(docs[0].content.contains("Provers are fast"));
}

#[test]
fn feed_full_content_description_skips_the_post_fetch() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = feed_adapter(dir.path(), "efblog", "https://blog.ethereum.org/en/feed.xml");
    let mut web = FakeWeb::default();
    web.texts.insert(
        "https://blog.ethereum.org/en/feed.xml".into(),
        fixture_text("feed_efblog.xml"),
    );
    // Deliberately NO fixture for the post URL: a fetch attempt would error.
    let (stats, _) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    assert_eq!(stats.fetched, 1);

    // And the wrapper parses into a document with the feed's metadata.
    let files = adapter.raw_files().unwrap();
    let docs = adapter.parse_file(&files[0]).unwrap();
    let doc = &docs[0];
    assert_eq!(doc.id, "efblog/2025/07/31/lean-ethereum");
    assert_eq!(doc.published, "2025-07-31T00:00:00Z");
    assert_eq!(doc.author.as_deref(), Some("Ethereum Foundation"));
    assert!(doc.content.contains("three pillars"));
    assert!(!doc.content.contains("<p>"), "HTML must be converted to text");
}

#[test]
fn feed_parse_extracts_article_text_from_fetched_html() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = feed_adapter(dir.path(), "vitalik", "https://vitalik.eth.limo/feed.xml");
    let mut web = FakeWeb::default();
    web.texts.insert(
        "https://vitalik.eth.limo/feed.xml".into(),
        fixture_text("feed_vitalik.xml"),
    );
    let post = fixture_text("post_vitalik.html");
    web.texts.insert(
        "https://vitalik.eth.limo/general/2026/07/28/obfuscation_part_ii_diamond_io.html".into(),
        post.clone(),
    );
    web.texts
        .insert("https://vitalik.eth.limo/general/2026/05/18/fv.html".into(), post);
    adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();

    let docs = adapter
        .parse_file(&dir.path().join("posts/general-2026-05-18-fv.json"))
        .unwrap();
    let doc = &docs[0];
    assert_eq!(doc.id, "vitalik/general/2026/05/18/fv");
    assert!(doc.content.contains("# A shallow dive into formal verification"));
    assert!(doc.content.contains("```\ndef verify"), "{}", doc.content);
    assert!(doc.content.contains("- Provers are slow"));
    assert!(!doc.content.contains("Home"), "nav chrome must be dropped");
    assert!(doc.content.contains("positive & accelerating"), "entities unescaped");
}

#[test]
fn erc_files_use_the_eip_key_but_title_as_erc() {
    // Real ethereum/ERCs files carry `eip:` frontmatter (kept after the
    // 2023 split); the designator comes from the file name.
    let dir = tempfile::tempdir().unwrap();
    let erc_dir = dir.path().join("files/ERCS");
    fs::create_dir_all(&erc_dir).unwrap();
    fs::write(
        erc_dir.join("erc-1046.md"),
        "---\neip: 1046\ntitle: tokenURI Interoperability\nauthor: someone\n\
         created: 2018-04-13\nstatus: Final\n---\n\nBody.",
    )
    .unwrap();
    let adapter = RepoAdapter {
        source_id: "ercs".into(),
        repo_url: "https://github.com/ethereum/ERCs".into(),
        branch: "master".into(),
        paths: vec!["ERCS".into()],
        doc_url: "https://ercs.ethereum.org/ERCS/{stem}".into(),
        file_types: vec!["md".into()],
        data_dir: dir.path().to_path_buf(),
        dates: Default::default(),
    };
    let docs = adapter
        .parse_file(&erc_dir.join("erc-1046.md"))
        .unwrap();
    assert_eq!(docs[0].title, "ERC-1046: tokenURI Interoperability");
    assert_eq!(docs[0].id, "ercs/erc-1046");
}

#[test]
fn interrupted_dates_pass_resumes_from_disk_state() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = repo_adapter(dir.path(), &["EIPS", "specs"]);
    let (mut web, _) = repo_web();
    adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();

    // Simulate an interruption having lost the dates file: files exist and
    // are byte-identical, but the date is gone.
    fs::remove_file(dir.path().join("dates.json")).unwrap();
    let (mut web2, requests2) = repo_web();
    let (stats, _) = adapter.sync(&mut web2, &everything(), &SyncState::default()).unwrap();
    assert_eq!(stats.fetched, 0, "files unchanged");
    let atom_hits = requests2.borrow().iter().filter(|u| *u == SPEC_ATOM).count();
    assert_eq!(atom_hits, 1, "the dateless spec file must be re-dated");
    assert!(fs::read_to_string(dir.path().join("dates.json"))
        .unwrap()
        .contains("2026-03-14"));
}

#[test]
fn a_dead_article_link_is_skipped_not_fatal() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = feed_adapter(dir.path(), "vitalik", "https://vitalik.eth.limo/feed.xml");
    let mut web = FakeWeb::default();
    web.texts.insert(
        "https://vitalik.eth.limo/feed.xml".into(),
        fixture_text("feed_vitalik.xml"),
    );
    // Only the SECOND item's page exists; the first (and its un-rebased
    // fallback) is dead.
    web.texts.insert(
        "https://vitalik.eth.limo/general/2026/05/18/fv.html".into(),
        fixture_text("post_vitalik.html"),
    );
    let (stats, _) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    assert_eq!(stats.fetched, 1, "the live item must not be starved");
    assert!(dir.path().join("posts/general-2026-05-18-fv.json").exists());
    assert!(!dir
        .path()
        .join("posts/general-2026-07-28-obfuscation_part_ii_diamond_io.json")
        .exists());
}

#[test]
fn repo_sync_skips_the_tarball_when_the_head_commit_has_not_moved() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = repo_adapter(dir.path(), &["EIPS", "specs"]);
    let (mut web, requests) = repo_web_with_head();
    let (_, advanced) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    assert!(tarball_requested(&requests), "the first sync must fetch it");

    // Nothing has been pushed. The tarball is the most expensive request in a
    // routine update — six minutes for EIPs — and it would teach nothing.
    let (mut web2, requests2) = repo_web_with_head();
    let (stats, advanced) = adapter.sync(&mut web2, &everything(), &advanced.unwrap()).unwrap();
    assert!(!tarball_requested(&requests2), "unchanged head, no download");
    assert_eq!(stats, wikipethia_fetch::SyncStats::default());
    assert!(advanced.is_none(), "a skipped sync claims nothing");
    assert!(dir.path().join("files/EIPS/eip-1.md").exists(), "and nothing is lost");
}

#[test]
fn a_paths_change_forces_a_resync_even_when_upstream_stands_still() {
    let dir = tempfile::tempdir().unwrap();
    let (mut web, _) = repo_web_with_head();
    let (_, advanced) = repo_adapter(dir.path(), &["EIPS"])
        .sync(&mut web, &everything(), &SyncState::default())
        .unwrap();
    assert!(!dir.path().join("files/specs/phase0/beacon-chain.md").exists());

    // sources.toml now asks for specs/ too. The head commit is identical, so
    // a SHA check alone would skip the download and the new path would stay
    // missing until someone else happened to push.
    let (mut web2, requests2) = repo_web_with_head();
    let (stats, _) = repo_adapter(dir.path(), &["EIPS", "specs"])
        .sync(&mut web2, &everything(), &advanced.unwrap())
        .unwrap();
    assert!(tarball_requested(&requests2), "the config changed, so the tree must be re-read");
    assert_eq!(stats.fetched, 1, "the newly wanted file");
    assert!(dir.path().join("files/specs/phase0/beacon-chain.md").exists());
}

#[test]
fn force_overrides_the_unchanged_head_shortcut() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = repo_adapter(dir.path(), &["EIPS", "specs"]);
    let (mut web, _) = repo_web_with_head();
    let (_, advanced) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();

    let (mut web2, requests2) = repo_web_with_head();
    let forced = SyncIntent {
        force: true,
        ..SyncIntent::default()
    };
    adapter.sync(&mut web2, &forced, &advanced.unwrap()).unwrap();
    assert!(tarball_requested(&requests2), "--force must reach past the checkpoint");
}

#[test]
fn a_routine_feed_sync_only_rechecks_recent_items() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = feed_adapter(dir.path(), "vitalik", "https://vitalik.eth.limo/feed.xml");
    const FV: &str = "https://vitalik.eth.limo/general/2026/05/18/fv.html";
    const OBFUSCATION: &str =
        "https://vitalik.eth.limo/general/2026/07/28/obfuscation_part_ii_diamond_io.html";

    // 40 filler items ahead of the two real ones pushes them past the
    // recheck window. Both real feeds are full archives — 632 items for the
    // EF blog — so this is the normal case, not a contrived one.
    let real = fixture_text("feed_vitalik.xml");
    let filler: String = (0..40)
        .map(|i| {
            format!(
                "<item><title>Filler {i}</title>\
                 <link>https://vitalik.eth.limo/general/2026/09/{:02}/filler{i}.html</link>\
                 <pubDate>Mon, 01 Sep 2026 00:00:00 GMT</pubDate>\
                 <description>x</description></item>",
                i + 1
            )
        })
        .collect();
    let padded = real.replacen("<item>", &format!("{filler}<item>"), 1);

    let mut web = FakeWeb::default();
    web.texts
        .insert("https://vitalik.eth.limo/feed.xml".into(), padded);
    let post = fixture_text("post_vitalik.html");
    web.texts.insert(OBFUSCATION.into(), post.clone());
    web.texts.insert(FV.into(), post.clone());
    for i in 0..40 {
        web.texts.insert(
            format!("https://vitalik.eth.limo/general/2026/09/{:02}/filler{i}.html", i + 1),
            post.clone(),
        );
    }
    let requests = Rc::clone(&web.requests);
    adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    assert_eq!(fs::read_dir(dir.path().join("posts")).unwrap().count(), 42);

    // Second run: only the newest 30 are re-read. The two real articles sit
    // at positions 40 and 41 and cost nothing.
    requests.borrow_mut().clear();
    let (stats, _) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    assert_eq!(stats.skipped, 42, "everything is unchanged either way");
    assert_eq!(requests.borrow().len(), 31, "the feed plus 30 articles");
    assert!(
        !requests.borrow().iter().any(|u| u == FV),
        "an item past the window must not be refetched"
    );

    // --full reaches all of them, which is how a correction to an old
    // article is recovered.
    requests.borrow_mut().clear();
    let full = SyncIntent {
        full: true,
        ..SyncIntent::default()
    };
    adapter.sync(&mut web, &full, &SyncState::default()).unwrap();
    assert!(requests.borrow().iter().any(|u| u == FV));
}

#[test]
fn a_full_content_feed_still_notices_corrections_to_old_articles() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = feed_adapter(dir.path(), "efblog", "https://blog.ethereum.org/en/feed.xml");
    let feed = fixture_text("feed_efblog.xml");
    let mut web = FakeWeb::default();
    web.texts
        .insert("https://blog.ethereum.org/en/feed.xml".into(), feed.clone());
    adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();

    // Pad the feed so the real item sits well past the recheck window. For a
    // feed that carries whole articles in its descriptions, comparing it
    // still costs no request — the corrected text arrived with the feed — so
    // skipping on position alone would serve stale text for no saving.
    // Over 1000 chars with a <p>, so `is_full_content` holds and the item
    // needs no request — the same shape as a real EF-blog description.
    let body = format!("<p>{}</p>", "filler ".repeat(200));
    let filler: String = (0..40)
        .map(|i| {
            format!(
                "<item><title>Filler {i}</title>\
                 <link>https://blog.ethereum.org/en/2026/09/{:02}/filler{i}</link>\
                 <pubDate>Tue, 01 Sep 2026 00:00:00 GMT</pubDate>\
                 <description>{body}</description></item>",
                i + 1,
            )
        })
        .collect();
    let corrected = feed
        .replacen("<item>", &format!("{filler}<item>"), 1)
        .replace("three pillars", "four pillars");

    let mut web2 = FakeWeb::default();
    web2.texts
        .insert("https://blog.ethereum.org/en/feed.xml".into(), corrected);
    let requests = Rc::clone(&web2.requests);
    let (stats, _) = adapter.sync(&mut web2, &everything(), &SyncState::default()).unwrap();
    assert_eq!(stats.updated, 1, "the corrected article");
    assert_eq!(
        requests.borrow().len(),
        1,
        "and it cost nothing but the feed itself"
    );

    let docs = adapter
        .parse_file(&dir.path().join("posts/2025-07-31-lean-ethereum.json"))
        .unwrap();
    assert!(docs[0].content.contains("four pillars"));
}

const MANDATE_MD: &str = "https://ethereum.org/content/foundation/mandate/index.md";

fn page_adapter(data_dir: &Path) -> PageAdapter {
    PageAdapter {
        source_id: "efmandate".into(),
        url: MANDATE_MD.into(),
        doc_url: "https://ethereum.org/foundation/mandate/".into(),
        published: "2026-03-13".into(),
        author: Some("Ethereum Foundation".into()),
        data_dir: data_dir.to_path_buf(),
    }
}

fn page_web(body: &str) -> FakeWeb {
    let mut web = FakeWeb::default();
    web.texts.insert(MANDATE_MD.into(), body.to_string());
    web
}

/// A page is fetched once. The sync that fetches it returns the record that
/// stops every later request; only `--force`, or a `url` edited in the
/// manifest, asks again.
#[test]
fn a_page_is_fetched_once_and_then_never_asked_for_again() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = page_adapter(dir.path());
    let page = fixture_text("page_ef_mandate_excerpt.md");
    assert!(adapter.raw_files().is_err(), "unsynced reads as an error, like the other kinds");

    let mut web = page_web(&page);
    let requests = Rc::clone(&web.requests);
    let (stats, advanced) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    assert_eq!((stats.fetched, stats.updated, stats.skipped), (1, 0, 0));
    assert_eq!(*requests.borrow(), [MANDATE_MD]);
    assert_eq!(adapter.raw_files().unwrap(), [dir.path().join("page.md")]);
    let recorded = advanced.expect("the fetch is recorded");
    assert_eq!(recorded.page_url, MANDATE_MD);

    // With that record: no request. This web serves nothing, so any request
    // would be an error.
    let mut offline = FakeWeb::default();
    let requests = Rc::clone(&offline.requests);
    let (stats, advanced) = adapter.sync(&mut offline, &everything(), &recorded).unwrap();
    assert_eq!((stats.fetched, stats.updated, stats.skipped), (0, 0, 1));
    assert!(advanced.is_none(), "nothing was fetched, so nothing is claimed");
    assert!(requests.borrow().is_empty());

    // The record travels in the corpus database; the raw file does not. A
    // downloaded corpus has the one without the other, and still must not
    // fetch — the document is already in its index.
    let elsewhere = tempfile::tempdir().unwrap();
    let downloaded = page_adapter(elsewhere.path());
    let (_, advanced) = downloaded
        .sync(&mut FakeWeb::default(), &everything(), &recorded)
        .unwrap();
    assert!(advanced.is_none());
    assert!(downloaded.raw_files().is_err(), "and no mirror appeared");

    // --force asks again, and takes what upstream now says.
    let edited = page.replace("rests on two pillars", "rests on three pillars");
    let force = SyncIntent { force: true, ..SyncIntent::default() };
    let (stats, advanced) = adapter.sync(&mut page_web(&edited), &force, &recorded).unwrap();
    assert_eq!((stats.fetched, stats.updated, stats.skipped), (0, 1, 0));
    assert!(advanced.is_some());
    let docs = adapter.parse_file(&dir.path().join("page.md")).unwrap();
    assert!(docs[0].content.contains("three pillars"));

    // So does a record made from another URL: `url` was edited in the
    // manifest, and what is on record is no longer what is declared.
    let moved = SyncState {
        page_url: "https://ethereum.org/content/old-path/index.md".into(),
        head_sha: "kept".into(),
        ..SyncState::default()
    };
    let mut web = page_web(&edited);
    let requests = Rc::clone(&web.requests);
    let (stats, advanced) = adapter.sync(&mut web, &everything(), &moved).unwrap();
    assert_eq!(requests.borrow().len(), 1);
    assert_eq!(stats.skipped, 1, "same bytes as on disk: fetched, not rewritten");
    let advanced = advanced.unwrap();
    assert_eq!(advanced.page_url, MANDATE_MD);
    assert_eq!(advanced.head_sha, "kept", "other kinds' fields ride along untouched");
}

/// The one fetch is kept, so it has to be the document. A moved endpoint
/// answers 200 with the site's HTML shell, a proxy with a one-line error;
/// any of these would be indexed under the page's title and — fetched once
/// — never replaced.
#[test]
fn a_page_sync_refuses_a_reply_that_is_not_the_document() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = page_adapter(dir.path());
    let page = fixture_text("page_ef_mandate_excerpt.md");
    adapter
        .sync(&mut page_web(&page), &everything(), &SyncState::default())
        .unwrap();

    for body in [
        "<!DOCTYPE html><html><body>Page not found</body></html>",
        "<!-- build 123 --><!DOCTYPE html><html><body>shell</body></html>",
        "\u{feff}\n <html lang=\"en\"><body>shell</body></html>",
        "",
        "  \n",
        "Not Found",
        "{\"error\":\"not found\"}",
        "---\ntitle: The Ethereum Foundation Mandate\n---\n\n<details>\n</details>\n",
    ] {
        let result = adapter.sync(&mut page_web(body), &everything(), &SyncState::default());
        let err = result.err().unwrap_or_else(|| panic!("accepted {body:?}"));
        assert!(err.to_string().contains("not a Markdown document"), "{body:?}: {err}");
    }
    assert_eq!(
        fs::read_to_string(dir.path().join("page.md")).unwrap(),
        page,
        "what was on disk is untouched"
    );
}

/// Everything a citation needs comes out right: the id from the rendered
/// page's path, the date and byline from the manifest, the title from the
/// front matter — and a body free of the site's scaffolding, which a
/// tokenizer would index as words.
#[test]
fn a_page_parses_into_one_citable_document() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = page_adapter(dir.path());
    adapter
        .sync(
            &mut page_web(&fixture_text("page_ef_mandate_excerpt.md")),
            &everything(),
            &SyncState::default(),
        )
        .unwrap();
    let docs = adapter.parse_file(&dir.path().join("page.md")).unwrap();
    assert_eq!(docs.len(), 1);
    let doc = &docs[0];
    assert_eq!(doc.id, "efmandate/mandate");
    assert_eq!(doc.source, "efmandate");
    assert_eq!(doc.url, "https://ethereum.org/foundation/mandate/");
    assert_eq!(doc.title, "The Ethereum Foundation Mandate");
    assert_eq!(doc.author.as_deref(), Some("Ethereum Foundation"));
    // The Mandate's own date, not the 2026-06-06 of the file's last edit.
    assert_eq!(doc.published, "2026-03-13T00:00:00Z");

    let body = &doc.content;
    assert!(body.starts_with("This mandate was originally published"), "{body}");
    assert!(body.contains("\n## I. ETHEREUM\n"), "anchor stripped:\n{body}");
    assert!(body.contains("\n### Technical Pillar\n"), "{body}");
    assert!(body.contains("\nSOURCE SEPPUKU LICENSE\n"), "the summary's words survive:\n{body}");
    assert!(body.contains("> By inclusion of this license"), "{body}");
    for scaffolding in ["{#", "<details", "<summary", "className", "</div>", "metaTitle", "hideEditButton"] {
        assert!(!body.contains(scaffolding), "{scaffolding:?} left in:\n{body}");
    }
    // Inline Markdown is content and stays as written.
    assert!(body.contains("[original mandate here](https://ethereum.foundation/ef-mandate.pdf)"));

    // A byte-order mark in front of the front matter hides neither it nor
    // the title.
    let with_bom = dir.path().join("bom.md");
    let bom_then_page = String::from('\u{feff}') + &fixture_text("page_ef_mandate_excerpt.md");
    fs::write(&with_bom, bom_then_page).unwrap();
    let doc = &adapter.parse_file(&with_bom).unwrap()[0];
    assert_eq!(doc.title, "The Ethereum Foundation Mandate");
    assert!(doc.content.starts_with("This mandate was originally published"), "{}", doc.content);
}

/// The first characters of a text, for a failure message. By character: a
/// byte slice of text that opens with "←" can land inside it and panic,
/// replacing the assertion's message with one about char boundaries.
fn head(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

/// What one site's pages carry inside `<article>` that is not the article.
const FURNITURE: [&str; 7] =
    [".crumb", ".xhead", ".xmeta", ".xfoot", ".backlink", ".byline", ".anchor"];

fn furnished_feed_adapter(dir: &Path) -> FeedAdapter {
    let mut adapter = feed_adapter(dir, "ethlabs", "https://ethlabs.org/writings/feed.xml");
    adapter.author_selector = Some(".xname, .byline a".into());
    adapter.drop_selectors = FURNITURE.map(String::from).to_vec();
    adapter
}

fn post_wrapper(fixture: &str, author: Value) -> Value {
    serde_json::json!({
        "title": "T",
        "url": "https://ethlabs.org/writings/x.html",
        "published": "2026-09-17T00:00:00Z",
        "author": author,
        "html": fixture_text(fixture),
    })
}

/// A co-authored article lists each author in its own element, inside the
/// block that is dropped from the text. A byline that stopped at the first
/// would leave the second in neither the author field nor the document.
#[test]
fn a_co_authored_page_names_every_author() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = furnished_feed_adapter(dir.path());
    let doc = &adapter.parse(&post_wrapper("post_ethlabs_coauthored.html", Value::Null)).unwrap()[0];
    assert_eq!(doc.author.as_deref(), Some("Barnabé Monnot, Binji"));
    assert!(doc.content.starts_with("# It's time for a Faster Ethereum"), "{}", head(&doc.content, 120));
    // The byline line as the page renders it. Its date alone is not
    // furniture: the essay's own prose says "as of September 17, 2026".
    for furniture in ["All writings", "@barnabemonnot", "@binji_x", "Binji · September 17, 2026"] {
        assert!(!doc.content.contains(furniture), "{furniture:?} survived");
    }

    // The other layout this site uses: a plain byline paragraph, no block.
    let doc = &adapter.parse(&post_wrapper("post_ethlabs_byline.html", Value::Null)).unwrap()[0];
    assert_eq!(doc.author.as_deref(), Some("Ethlabs"));
    assert_eq!(doc.content, "# Tracking the Glamsterdam discussion\n\nTldr:");
}

/// The feed's own author wins when it has one. An empty `<author/>` is not
/// one: stored as "", it must not shadow the page's byline.
#[test]
fn a_blank_feed_author_falls_back_to_the_page_byline() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = furnished_feed_adapter(dir.path());
    let parse = |author: Value| {
        adapter.parse(&post_wrapper("post_ethlabs_byline.html", author)).unwrap()[0].author.clone()
    };
    assert_eq!(parse(serde_json::json!("Someone From The Feed")).as_deref(), Some("Someone From The Feed"));
    assert_eq!(parse(serde_json::json!("")).as_deref(), Some("Ethlabs"));
    assert_eq!(parse(serde_json::json!("  ")).as_deref(), Some("Ethlabs"));
}

/// A drop selector that matches the article itself empties every document
/// of the source. That must be an error, not a quiet "no article text":
/// the index reads a skipped document as removed and would unindex them
/// all, for one wrong word in the manifest.
#[test]
fn a_drop_selector_that_empties_the_article_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let mut adapter = furnished_feed_adapter(dir.path());
    adapter.drop_selectors.push("article".into());
    let err = adapter
        .parse(&post_wrapper("post_ethlabs_coauthored.html", Value::Null))
        .unwrap_err()
        .to_string();
    assert!(err.contains("remove the whole article"), "{err}");

    // A page with no article text to begin with is still only skipped.
    adapter.drop_selectors.clear();
    let empty = serde_json::json!({
        "title": "T", "url": "https://ethlabs.org/writings/x.html",
        "published": "2026-09-17T00:00:00Z", "author": null,
        "html": "<html><body><article></article></body></html>",
    });
    assert!(adapter.parse(&empty).unwrap().is_empty());
}

/// A feed whose items name no author, and whose pages keep their furniture
/// inside `<article>` as ordinary paragraphs: a breadcrumb, a byline block,
/// a "published as" line, a link back to the original. The manifest says
/// where the byline is and what to leave out; nothing about the site lives
/// in the adapter.
#[test]
fn a_feed_page_gives_up_its_byline_and_loses_its_furniture() {
    const FEED: &str = "https://ethlabs.org/writings/feed.xml";
    let dir = tempfile::tempdir().unwrap();
    let mut web = FakeWeb::default();
    web.texts.insert(FEED.into(), fixture_text("feed_ethlabs.xml"));
    for page in ["updates/week-24.html", "writings/pqai-accounts-today.html"] {
        web.texts
            .insert(format!("https://ethlabs.org/{page}"), fixture_text("post_ethlabs.html"));
    }

    let mut adapter = feed_adapter(dir.path(), "ethlabs", FEED);
    let (stats, _) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    assert_eq!(stats.fetched, 2);
    let raw = dir.path().join("posts/updates-week-24.json");

    // As any feed is parsed today: no author, and the furniture is text.
    let plain = &adapter.parse_file(&raw).unwrap()[0];
    assert_eq!(plain.author, None);
    assert!(plain.content.starts_with("← All writings"), "{}", head(&plain.content, 80));
    assert!(plain.content.contains("Read the original on X"));

    // With the two settings, applied to the same file on disk — no refetch.
    adapter.author_selector = Some(".xname, .byline a".into());
    adapter.drop_selectors = FURNITURE.map(String::from).to_vec();
    let doc = &adapter.parse_file(&raw).unwrap()[0];
    assert_eq!(doc.id, "ethlabs/updates/week-24");
    assert_eq!(doc.url, "https://ethlabs.org/updates/week-24.html");
    assert_eq!(doc.title, "A recap of this week (century?) in cryptography. Ethlabs Week 24.");
    assert_eq!(doc.author.as_deref(), Some("Binji"));
    assert_eq!(doc.published, "2026-12-06T20:39:10Z");
    assert!(
        doc.content.starts_with(
            "# A recap of this week (century?) in cryptography. Ethlabs Week 24.\n\nHere is (almost) everything"
        ),
        "{}",
        head(&doc.content, 160)
    );
    assert!(doc.content.contains("\n\n## Previously, on planet Earth\n\n"), "heading anchors are furniture too");
    assert!(doc.content.ends_with("All hands on deck.\n\npqai27."), "{}", doc.content);
    // The byline block renders as "Binji@binji_x". The handle on its own is
    // not furniture: this article embeds one of the author's own posts.
    assert!(plain.content.contains("Binji@binji_x"));
    for furniture in ["All writings", "Read the original", "Binji@binji_x", "published as an"] {
        assert!(!doc.content.contains(furniture), "{furniture:?} survived");
    }
}

// ---- Discord archive ----------------------------------------------------

const ARCHIVE_ATOM: &str = "https://github.com/ethereum/eth-rnd-archive/commits/master.atom";
/// The newest commit in `commits.atom`.
const HEAD: &str = "abc123";
/// pq-el's tree hash in `discord_root_tree.json`.
const EL_TREE: &str = "14572c0a377af5af359583c84835d33db4529076";
/// The blob hash `discord_channel_tree.json` gives pq-el/2026-11-25.json.
const DAY_25_BLOB: &str = "de773836f3b756bd08e60edc7d9e33757cea0866";

const DAY_24: &str = "pq-el/2026-11-24.json";
const DAY_25: &str = "pq-el/2026-11-25.json";
const THREAD_DAY: &str = "pq-el/_threads/Native System Contracts/2026-12-02.json";
const THREAD_DAY_ENCODED: &str = "pq-el/_threads/Native%20System%20Contracts/2026-12-02.json";

fn archive_adapter(data_dir: &Path, channels: &[&str]) -> DiscordArchiveAdapter {
    DiscordArchiveAdapter {
        source_id: "ethrnd".into(),
        repo_url: "https://github.com/ethereum/eth-rnd-archive".into(),
        branch: "master".into(),
        channels: channels.iter().map(|c| c.to_string()).collect(),
        data_dir: data_dir.to_path_buf(),
    }
}

fn raw_url(head: &str, encoded_path: &str) -> String {
    format!("https://raw.githubusercontent.com/ethereum/eth-rnd-archive/{head}/{encoded_path}")
}

fn root_tree_url(head: &str) -> String {
    format!("https://api.github.com/repos/ethereum/eth-rnd-archive/git/trees/{head}")
}

fn channel_tree_url(tree: &str) -> String {
    format!("https://api.github.com/repos/ethereum/eth-rnd-archive/git/trees/{tree}?recursive=1")
}

/// The archive with `head` as its newest commit and pq-el's tree, hashed
/// `tree`, listing `channel_tree`. Every day file answers at that commit.
fn archive_web_at(head: &str, tree: &str, channel_tree: &str) -> (FakeWeb, Rc<RefCell<Vec<String>>>) {
    let mut web = FakeWeb::default();
    web.texts
        .insert(ARCHIVE_ATOM.into(), fixture_text("commits.atom").replace(HEAD, head));
    web.texts.insert(
        root_tree_url(head),
        fixture_text("discord_root_tree.json").replace(EL_TREE, tree),
    );
    web.texts.insert(channel_tree_url(tree), channel_tree.to_string());
    for (path, fixture) in [
        (DAY_24, "discord_day.json"),
        (DAY_25, "discord_day.json"),
        (THREAD_DAY_ENCODED, "discord_thread_day.json"),
    ] {
        web.texts.insert(raw_url(head, path), fixture_text(fixture));
    }
    let requests = Rc::clone(&web.requests);
    (web, requests)
}

/// The archive exactly as the fixtures recorded it.
fn archive_web() -> (FakeWeb, Rc<RefCell<Vec<String>>>) {
    archive_web_at(HEAD, EL_TREE, &fixture_text("discord_channel_tree.json"))
}

/// The same archive one push later: a new head, pq-el's tree rehashed, and
/// 2026-11-25 — a day still being written to — carrying a new blob hash.
fn archive_web_one_push_later() -> (FakeWeb, Rc<RefCell<Vec<String>>>) {
    archive_web_at(
        "fed999",
        "aaaa1111",
        &fixture_text("discord_channel_tree.json").replace(DAY_25_BLOB, "0000beef"),
    )
}

fn day_file_requests(requests: &Rc<RefCell<Vec<String>>>) -> Vec<String> {
    requests
        .borrow()
        .iter()
        .filter(|u| u.starts_with("https://raw.githubusercontent.com/"))
        .cloned()
        .collect()
}

fn archive_files(adapter: &DiscordArchiveAdapter, dir: &Path) -> Vec<String> {
    adapter
        .raw_files()
        .unwrap()
        .iter()
        .map(|p| p.strip_prefix(dir.join("files")).unwrap().to_string_lossy().into_owned())
        .collect()
}

/// First sync of one channel: three requests to learn what exists, then one
/// per day file — channel days and thread days, never an attachment.
#[test]
fn an_archive_sync_fetches_day_files_and_leaves_attachments_alone() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = archive_adapter(dir.path(), &["pq-el"]);
    assert!(adapter.raw_files().is_err(), "unsynced reads as an error, like the other kinds");

    let (mut web, requests) = archive_web();
    let (stats, advanced) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    assert_eq!((stats.fetched, stats.updated, stats.skipped, stats.pruned), (3, 0, 0, 0));
    assert_eq!(archive_files(&adapter, dir.path()), [DAY_24, DAY_25, THREAD_DAY]);

    assert_eq!(
        *requests.borrow(),
        [
            ARCHIVE_ATOM.to_string(),
            root_tree_url(HEAD),
            channel_tree_url(EL_TREE),
            raw_url(HEAD, DAY_24),
            raw_url(HEAD, DAY_25),
            raw_url(HEAD, THREAD_DAY_ENCODED),
        ],
        "every file is pinned to the head commit, and no .bin is asked for"
    );

    let next = advanced.expect("a complete walk advances the checkpoint");
    assert_eq!(next.head_sha, HEAD);
    assert_eq!(next.blobs.len(), 3);
    assert_eq!(next.blobs[DAY_25], DAY_25_BLOB);
}

/// Three levels of "nothing to do", each cheaper than a fetch: the same
/// head costs one request, a new head with pq-el untouched costs two.
#[test]
fn an_archive_sync_asks_for_nothing_it_already_holds() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = archive_adapter(dir.path(), &["pq-el"]);
    let (mut web, _) = archive_web();
    let (_, advanced) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    let synced = advanced.unwrap();

    let (mut web, requests) = archive_web();
    let (stats, advanced) = adapter.sync(&mut web, &everything(), &synced).unwrap();
    assert_eq!(*requests.borrow(), [ARCHIVE_ATOM.to_string()]);
    assert_eq!(stats.processed(), 0);
    assert!(advanced.is_none(), "an unchanged head earns no advance");

    // Upstream pushes hourly, for 170 channels. Most pushes do not touch ours.
    let (mut web, requests) =
        archive_web_at("fed999", EL_TREE, &fixture_text("discord_channel_tree.json"));
    let (stats, advanced) = adapter.sync(&mut web, &everything(), &synced).unwrap();
    assert_eq!(*requests.borrow(), [ARCHIVE_ATOM.to_string(), root_tree_url("fed999")]);
    assert_eq!(stats.processed(), 0);
    let next = advanced.expect("the new head is recorded, so the next run stops at one request");
    assert_eq!(next.head_sha, "fed999");
    assert_eq!(next.blobs, synced.blobs, "an untouched channel keeps its record");
}

#[test]
fn one_changed_day_refetches_one_file() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = archive_adapter(dir.path(), &["pq-el"]);
    let (mut web, _) = archive_web();
    let (_, advanced) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();

    let (mut web, requests) = archive_web_one_push_later();
    let (stats, advanced) = adapter.sync(&mut web, &everything(), &advanced.unwrap()).unwrap();
    assert_eq!((stats.fetched, stats.updated, stats.skipped), (0, 1, 2));
    assert_eq!(day_file_requests(&requests), [raw_url("fed999", DAY_25)]);
    assert_eq!(advanced.unwrap().blobs[DAY_25], "0000beef");
}

/// A first sync is thousands of requests. Killed partway, it must pick up
/// where it stopped — from the per-channel state on disk, since the
/// checkpoint is only ever written at the end.
#[test]
fn an_interrupted_archive_sync_resumes_from_what_is_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = archive_adapter(dir.path(), &["pq-el"]);
    let (mut web, _) = archive_web();
    web.texts.remove(&raw_url(HEAD, DAY_25));
    assert!(adapter.sync(&mut web, &everything(), &SyncState::default()).is_err());
    assert_eq!(archive_files(&adapter, dir.path()), [DAY_24]);

    let (mut web, requests) = archive_web();
    let (stats, advanced) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    assert_eq!((stats.fetched, stats.skipped), (2, 1));
    assert_eq!(
        day_file_requests(&requests),
        [raw_url(HEAD, DAY_25), raw_url(HEAD, THREAD_DAY_ENCODED)]
    );
    assert_eq!(advanced.unwrap().blobs.len(), 3);
}

/// A downloaded corpus has the documents and the checkpoint but no raw
/// files. Its update must fetch what changed since the snapshot, not every
/// file the archive holds.
#[test]
fn a_downloaded_corpus_fetches_only_what_changed() {
    let publisher = tempfile::tempdir().unwrap();
    let (mut web, _) = archive_web();
    let (_, advanced) = archive_adapter(publisher.path(), &["pq-el"])
        .sync(&mut web, &everything(), &SyncState::default())
        .unwrap();
    let shipped = advanced.unwrap();
    let downloaded = SyncIntent { mirror_absent: true, ..SyncIntent::default() };

    // Nothing upstream has moved since the snapshot: one request.
    let dir = tempfile::tempdir().unwrap();
    let adapter = archive_adapter(dir.path(), &["pq-el"]);
    let (mut web, requests) = archive_web();
    let (stats, _) = adapter.sync(&mut web, &downloaded, &shipped).unwrap();
    assert_eq!(*requests.borrow(), [ARCHIVE_ATOM.to_string()]);
    assert_eq!(stats.processed(), 0);

    // One push later: the one changed day, and nothing else.
    let (mut web, requests) = archive_web_one_push_later();
    let (stats, advanced) = adapter.sync(&mut web, &downloaded, &shipped).unwrap();
    assert_eq!((stats.fetched, stats.updated, stats.skipped), (0, 1, 2));
    assert_eq!(day_file_requests(&requests), [raw_url("fed999", DAY_25)]);
    assert_eq!(archive_files(&adapter, dir.path()), [DAY_25]);
    let next = advanced.unwrap();
    assert_eq!(next.blobs.len(), 3, "the checkpoint still speaks for the files not on disk");
    assert_eq!(next.blobs[DAY_25], "0000beef");

    // And the run after that, with the mirror still partial, stays quiet.
    let (mut web, requests) = archive_web_one_push_later();
    let (stats, _) = adapter.sync(&mut web, &downloaded, &next).unwrap();
    assert_eq!(*requests.borrow(), [ARCHIVE_ATOM.to_string()]);
    assert_eq!(stats.processed(), 0);

    // `--full` is how the mirror is rebuilt on purpose: every file not on
    // disk is fetched, whatever the checkpoint says.
    let full = SyncIntent { full: true, ..downloaded };
    let (mut web, requests) = archive_web_one_push_later();
    let (stats, _) = adapter.sync(&mut web, &full, &next).unwrap();
    assert_eq!((stats.updated, stats.skipped), (2, 1));
    assert_eq!(day_file_requests(&requests).len(), 2);
    assert_eq!(archive_files(&adapter, dir.path()), [DAY_24, DAY_25, THREAD_DAY]);
}

/// The other side of trusting the checkpoint: without the downloaded-corpus
/// flag, a file that is not on disk is missing. A wiped data dir must be
/// refetched, or the index would read the whole source as deleted.
#[test]
fn a_wiped_mirror_is_refetched_rather_than_taken_on_the_checkpoints_word() {
    let first = tempfile::tempdir().unwrap();
    let (mut web, _) = archive_web();
    let (_, advanced) = archive_adapter(first.path(), &["pq-el"])
        .sync(&mut web, &everything(), &SyncState::default())
        .unwrap();

    let wiped = tempfile::tempdir().unwrap();
    let adapter = archive_adapter(wiped.path(), &["pq-el"]);
    let (mut web, requests) = archive_web();
    let (stats, _) = adapter.sync(&mut web, &everything(), &advanced.unwrap()).unwrap();
    assert_eq!(day_file_requests(&requests).len(), 3);
    assert_eq!(stats.processed(), 3);
    assert_eq!(archive_files(&adapter, wiped.path()).len(), 3);
}

/// Each of these looks, to a naive diff, like a channel that lost its files.
/// All three must fail loudly and leave the mirror as it was.
#[test]
fn a_listing_that_cannot_be_trusted_prunes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = archive_adapter(dir.path(), &["pq-el"]);
    let (mut web, _) = archive_web();
    adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    let listing = fixture_text("discord_channel_tree.json");

    // A channel that is no longer a directory upstream (renamed, most likely).
    let renamed = archive_adapter(dir.path(), &["pq-el", "pq-renamed"]);
    let (mut web, requests) = archive_web();
    let err = renamed.sync(&mut web, &everything(), &SyncState::default()).unwrap_err();
    assert!(err.to_string().contains("pq-renamed"), "{err}");
    assert!(day_file_requests(&requests).is_empty(), "refused before any channel was touched");

    // GitHub cut the listing short.
    let (mut web, _) = archive_web_at(
        "fed999",
        "aaaa1111",
        &listing.replace("\"truncated\": false", "\"truncated\": true"),
    );
    let err = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap_err();
    assert!(err.to_string().contains("truncated"), "{err}");

    // The channel lists nothing we recognise: a layout change, not a purge.
    let (mut web, _) = archive_web_at("fed999", "aaaa1111", &listing.replace(".json\"", ".txt\""));
    let err = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap_err();
    assert!(err.to_string().contains("refusing to prune"), "{err}");

    assert_eq!(archive_files(&adapter, dir.path()), [DAY_24, DAY_25, THREAD_DAY]);
}

#[test]
fn a_day_removed_upstream_is_pruned() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = archive_adapter(dir.path(), &["pq-el"]);
    let (mut web, _) = archive_web();
    let (_, advanced) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();

    let mut listing: Value = serde_json::from_str(&fixture_text("discord_channel_tree.json")).unwrap();
    listing["tree"]
        .as_array_mut()
        .unwrap()
        .retain(|entry| entry["path"] != "2026-11-25.json");
    let (mut web, requests) = archive_web_at("fed999", "aaaa1111", &listing.to_string());
    let (stats, advanced) = adapter.sync(&mut web, &everything(), &advanced.unwrap()).unwrap();
    assert_eq!((stats.pruned, stats.skipped), (1, 2));
    assert!(day_file_requests(&requests).is_empty());
    assert_eq!(archive_files(&adapter, dir.path()), [DAY_24, THREAD_DAY]);
    assert!(!advanced.unwrap().blobs.contains_key(DAY_25));
}

/// `--limit` sees an arbitrary slice: it keeps what it fetched and claims
/// nothing — no checkpoint, no "this channel is done".
#[test]
fn a_limited_archive_sync_keeps_its_files_and_claims_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = archive_adapter(dir.path(), &["pq-el"]);
    let limited = SyncIntent { limit: Some(1), ..SyncIntent::default() };
    let (mut web, _) = archive_web();
    let (stats, advanced) = adapter.sync(&mut web, &limited, &SyncState::default()).unwrap();
    assert_eq!(stats.fetched, 1);
    assert!(advanced.is_none());

    let (mut web, requests) = archive_web();
    let (stats, advanced) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    assert_eq!((stats.fetched, stats.skipped), (2, 1));
    assert!(requests.borrow().contains(&channel_tree_url(EL_TREE)), "the channel was listed again");
    assert!(advanced.is_some());
}

/// A 200 that is not a day of chat — an error page, a Git LFS pointer —
/// must not land on disk to be indexed as one. One such file is skipped
/// rather than fatal: upstream pushes hourly, and a single truncated commit
/// must not cost the source every file and channel sorted after it.
#[test]
fn one_reply_that_is_not_a_day_of_chat_is_skipped_and_asked_for_again() {
    let pointer = "version https://git-lfs.github.com/spec/v1\noid sha256:0c03dd\nsize 131\n";
    let dir = tempfile::tempdir().unwrap();
    let adapter = archive_adapter(dir.path(), &["pq-el"]);
    let (mut web, _) = archive_web();
    web.texts.insert(raw_url(HEAD, DAY_24), pointer.into());
    let (stats, advanced) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    assert_eq!(stats.fetched, 2, "the files after the bad one are still fetched");
    assert_eq!(archive_files(&adapter, dir.path()), [DAY_25, THREAD_DAY]);
    let next = advanced.unwrap();
    assert!(!next.blobs.contains_key(DAY_24), "nothing is recorded for a file not held");
    // The channel is not done, so the index must not prune against it…
    assert!(!adapter.mirror_complete());

    // …and the next run, at the very same commit, asks for that file again.
    let (mut web, requests) = archive_web();
    let (stats, _) = adapter.sync(&mut web, &everything(), &next).unwrap();
    assert_eq!(day_file_requests(&requests), [raw_url(HEAD, DAY_24)]);
    assert_eq!((stats.fetched, stats.skipped), (1, 2));
    assert!(adapter.mirror_complete());
}

/// Several in a row is the host, not the files. Stop, rather than spend a
/// request on every remaining file to collect the same answer.
#[test]
fn three_bad_replies_in_a_row_stop_the_sync() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = archive_adapter(dir.path(), &["pq-el"]);
    let (mut web, _) = archive_web();
    for path in [DAY_24, DAY_25, THREAD_DAY_ENCODED] {
        web.texts.insert(raw_url(HEAD, path), "<html>Service unavailable</html>".into());
    }
    let err = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap_err();
    assert!(err.to_string().contains("looks like the host"), "{err}");
    assert!(archive_files(&adapter, dir.path()).is_empty());
}

/// What the index asks before its deletion pass. A mirror being rebuilt one
/// request per file is a slice of the source until the rebuild finishes, and
/// pruning against a slice would unindex everything not yet refetched.
#[test]
fn the_mirror_is_complete_only_after_a_pass_runs_to_its_end() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = archive_adapter(dir.path(), &["pq-el"]);
    assert!(!adapter.mirror_complete(), "never synced");

    let limited = SyncIntent { limit: Some(1), ..SyncIntent::default() };
    let (mut web, _) = archive_web();
    adapter.sync(&mut web, &limited, &SyncState::default()).unwrap();
    assert!(!adapter.mirror_complete(), "a --limit run saw a slice");

    let (mut web, _) = archive_web();
    let (_, advanced) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    assert!(adapter.mirror_complete());

    // A wiped mirror whose refetch dies partway: the case this exists for.
    fs::remove_dir_all(dir.path().join("files")).unwrap();
    let (mut web, _) = archive_web();
    web.texts.remove(&raw_url(HEAD, DAY_25));
    assert!(adapter.sync(&mut web, &everything(), &advanced.unwrap()).is_err());
    assert_eq!(archive_files(&adapter, dir.path()), [DAY_24]);
    assert!(!adapter.mirror_complete(), "one of three files is not the source");
}

#[test]
fn a_channel_day_parses_into_one_citable_transcript() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = archive_adapter(dir.path(), &["pq-el"]);
    let (mut web, _) = archive_web();
    adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();

    let docs = adapter.parse_file(&dir.path().join("files").join(DAY_24)).unwrap();
    assert_eq!(docs.len(), 1, "a day is one document, not one per message");
    let doc = &docs[0];
    assert_eq!(doc.id, "ethrnd/pq-el/2026-11-24");
    assert_eq!(doc.source, "ethrnd");
    assert_eq!(doc.url, "https://github.com/ethereum/eth-rnd-archive/blob/master/pq-el/2026-11-24.json");
    // The date is in the title because search caps results per title.
    assert_eq!(doc.title, "#pq-el — 2026-11-24");
    assert_eq!(doc.published, "2026-11-24T00:23:53Z");
    assert_eq!(doc.author, None);

    // Five messages from three people, each under its own speaker and time.
    assert!(
        doc.content.starts_with("**derekchiang** · 00:23\nas i understand it (@user can correct me"),
        "{}",
        &doc.content[..120]
    );
    // The same person sixteen minutes later is headed again: one header per
    // speaker would have left the second message looking like 00:23.
    assert!(doc.content.contains("\n\n**derekchiang** · 00:39\nwhat's less clear to me"));
    assert_eq!(doc.content.matches("**kevaundray** · ").count(), 2);
    assert!(doc.content.contains("\n\n**lightclient** · 00:59\n"));
    assert!(!doc.content.contains("<@"), "unresolved mention ids are noise");

    assert_eq!(doc.meta["channel"], "pq-el");
    assert_eq!(doc.meta["category"], "Post-Quantum");
    assert_eq!(doc.meta["messages"], 5);
    assert_eq!(
        doc.meta["participants"],
        serde_json::json!(["derekchiang", "kevaundray", "lightclient"])
    );
    assert!(!doc.meta.contains_key("thread"));
    // No topic_id: the MCP tools key thread behaviour on it, and a day of
    // chat is a standalone document to them.
    assert!(!doc.meta.contains_key("topic_id"));
}

#[test]
fn a_thread_day_is_titled_by_its_thread_and_cited_at_an_encoded_url() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = archive_adapter(dir.path(), &["pq-el"]);
    let (mut web, _) = archive_web();
    adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();

    let docs = adapter.parse_file(&dir.path().join("files").join(THREAD_DAY)).unwrap();
    let doc = &docs[0];
    assert_eq!(doc.id, "ethrnd/pq-el/_threads/Native System Contracts/2026-12-02");
    // No date: a thread's days share a title, so the per-title cap treats
    // the thread as one conversation.
    assert_eq!(doc.title, "#pq-el › Native System Contracts");
    assert_eq!(
        doc.url,
        format!("https://github.com/ethereum/eth-rnd-archive/blob/master/{THREAD_DAY_ENCODED}")
    );
    assert_eq!(doc.published, "2026-12-02T07:42:35Z");
    assert_eq!(doc.meta["thread"], "Native System Contracts");
    assert!(doc.content.contains("yes, let's use #channel"));
    assert!(doc.content.contains("on the call @user."));
}

/// What the fixtures happen not to contain: a GIF-only message (the archive
/// stores it empty), an attachment, a missing author, and both spellings of
/// the attachments key — the archive's README uses one, its files the other.
#[test]
fn empty_messages_are_dropped_and_attachments_are_named() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = archive_adapter(dir.path(), &["pq-el"]);
    let channel = dir.path().join("files/pq-el");
    fs::create_dir_all(&channel).unwrap();

    let day = channel.join("2026-01-02.json");
    fs::write(
        &day,
        r#"[
          {"author": "a", "content": "", "created_at": "2026-01-02T10:00:00+00:00", "attachments": []},
          {"author": "a", "content": "benchmarks", "created_at": "2026-01-02T10:01:00+00:00",
           "attachments": [{"type": "image/png", "origin_name": "bench.png", "content": "0c03dd"}]},
          {"author": null, "content": "", "created_at": "2026-01-02T10:02:00+00:00",
           "attachements": [{"type": "application/pdf", "origin_name": "", "content": "55d267"}]}
        ]"#,
    )
    .unwrap();
    let doc = &adapter.parse_file(&day).unwrap()[0];
    assert_eq!(
        doc.content,
        "**a** · 10:01\nbenchmarks\n[attachment: bench.png]\n\n**unknown** · 10:02\n[attachment]"
    );
    assert_eq!(doc.meta["messages"], 2);
    assert_eq!(doc.published, "2026-01-02T10:01:00Z", "dated by the first message kept");

    // Nothing left to say: no document, rather than an empty one.
    let silent = channel.join("2026-01-03.json");
    fs::write(&silent, r#"[{"author": "a", "content": "  ", "created_at": "2026-01-03T10:00:00+00:00"}]"#).unwrap();
    assert!(adapter.parse_file(&silent).unwrap().is_empty());
}

/// A burst — one person, one minute — runs on under a single header. The
/// header returns as soon as either the speaker or the minute changes.
#[test]
fn a_header_marks_every_change_of_speaker_or_minute() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = archive_adapter(dir.path(), &["pq-el"]);
    let channel = dir.path().join("files/pq-el");
    fs::create_dir_all(&channel).unwrap();
    let day = channel.join("2026-01-02.json");
    fs::write(
        &day,
        r#"[
          {"author": "a", "content": "one", "created_at": "2026-01-02T09:00:05+00:00"},
          {"author": "a", "content": "two", "created_at": "2026-01-02T09:00:40+00:00"},
          {"author": "a", "content": "three", "created_at": "2026-01-02T17:00:00+00:00"},
          {"author": "b", "content": "four", "created_at": "2026-01-02T17:00:30+00:00"}
        ]"#,
    )
    .unwrap();
    let doc = &adapter.parse_file(&day).unwrap()[0];
    assert_eq!(
        doc.content,
        "**a** · 09:00\none\n\ntwo\n\n**a** · 17:00\nthree\n\n**b** · 17:00\nfour"
    );
}

/// Sync records a file's hash and never asks for it again, so a day that
/// could not be parsed whole would fail on every index run.
#[test]
fn a_malformed_message_costs_itself_and_not_the_day() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = archive_adapter(dir.path(), &["pq-el"]);
    let channel = dir.path().join("files/pq-el");
    fs::create_dir_all(&channel).unwrap();
    let day = channel.join("2026-01-02.json");
    fs::write(
        &day,
        r#"[
          {"author": "a", "content": 123, "created_at": "2026-01-02T09:00:00+00:00"},
          "not a message at all",
          {"author": "b", "content": "still here", "created_at": "2026-01-02T09:05:00+00:00"}
        ]"#,
    )
    .unwrap();
    let doc = &adapter.parse_file(&day).unwrap()[0];
    assert_eq!(doc.content, "**b** · 09:05\nstill here");
    assert_eq!(doc.meta["messages"], 1);
}

/// Chat is casual about closing code fences, and the chunker carries fence
/// state across the whole document. Measured on the real archive before the
/// fix: one one-line fenced quote in allcoredevs/2021-03-03 swallowed the
/// next 42 speaker turns into a single block, cut every 2,000 characters.
#[test]
fn one_unclosed_fence_does_not_swallow_the_rest_of_the_day() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = archive_adapter(dir.path(), &["pq-el"]);
    let channel = dir.path().join("files/pq-el");
    fs::create_dir_all(&channel).unwrap();

    let mut messages = vec![serde_json::json!({
        "author": "quoter",
        "content": "```the spec says validators MUST do this```",
        "created_at": "2026-01-02T09:00:00+00:00",
    })];
    for minute in 1..=45 {
        messages.push(serde_json::json!({
            "author": if minute % 2 == 0 { "alice" } else { "bob" },
            "content": format!("message {minute}: {}", "a point about aggregation ".repeat(5)),
            "created_at": format!("2026-01-02T09:{minute:02}:00+00:00"),
        }));
    }
    let day = channel.join("2026-01-02.json");
    fs::write(&day, serde_json::to_string(&messages).unwrap()).unwrap();

    let doc = &adapter.parse_file(&day).unwrap()[0];
    let paragraphs: Vec<&str> = doc.content.split("\n\n").collect();
    let chunks = wikipethia_core::chunk(&doc.content);
    assert!(chunks.len() > 2, "long enough to need several chunks");
    for chunk in &chunks {
        for piece in chunk.split("\n\n") {
            assert!(
                paragraphs.contains(&piece),
                "a chunk was cut inside a message: {piece:?}"
            );
        }
    }
}

/// `rm -rf data/<id>/files` is how a person asks for a refetch. The state
/// directory survives it — and a stamp trusted without looking at the files
/// would answer "unchanged", after which the index would find no raw files
/// and unindex the whole source.
#[test]
fn deleting_the_files_while_the_state_survives_refetches_them() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = archive_adapter(dir.path(), &["pq-el"]);
    let (mut web, _) = archive_web();
    let (_, advanced) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    let synced = advanced.unwrap();

    fs::remove_dir_all(dir.path().join("files")).unwrap();
    assert!(dir.path().join("state/pq-el.json").is_file());

    // Same head, same checkpoint: every reason to take the shortcut but one.
    let (mut web, requests) = archive_web();
    let (stats, _) = adapter.sync(&mut web, &everything(), &synced).unwrap();
    assert_eq!(day_file_requests(&requests).len(), 3);
    assert_eq!(stats.processed(), 3);
    assert_eq!(archive_files(&adapter, dir.path()), [DAY_24, DAY_25, THREAD_DAY]);

    // One file gone is enough to stop trusting the channel's stamp.
    fs::remove_file(dir.path().join("files").join(DAY_24)).unwrap();
    let (mut web, requests) = archive_web();
    adapter.sync(&mut web, &everything(), &synced).unwrap();
    assert_eq!(day_file_requests(&requests), [raw_url(HEAD, DAY_24)]);
}

/// A pass on a downloaded corpus finishes without most of the channel's
/// files on disk — correctly. Its stamp must not vouch for them to a later
/// run that has no checkpoint to lean on, such as a fresh `build` in the
/// same clone.
#[test]
fn a_downloaded_pass_does_not_vouch_for_files_it_never_fetched() {
    let publisher = tempfile::tempdir().unwrap();
    let (mut web, _) = archive_web();
    let (_, advanced) = archive_adapter(publisher.path(), &["pq-el"])
        .sync(&mut web, &everything(), &SyncState::default())
        .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let adapter = archive_adapter(dir.path(), &["pq-el"]);
    let downloaded = SyncIntent { mirror_absent: true, ..SyncIntent::default() };
    let (mut web, _) = archive_web_one_push_later();
    adapter.sync(&mut web, &downloaded, &advanced.unwrap()).unwrap();
    assert_eq!(archive_files(&adapter, dir.path()), [DAY_25]);

    // A new database: no flag, no checkpoint, and the same upstream tree.
    let (mut web, requests) = archive_web_one_push_later();
    let (stats, _) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    assert_eq!(
        day_file_requests(&requests),
        [raw_url("fed999", DAY_24), raw_url("fed999", THREAD_DAY_ENCODED)]
    );
    assert_eq!((stats.fetched, stats.skipped), (2, 1));
    assert_eq!(archive_files(&adapter, dir.path()), [DAY_24, DAY_25, THREAD_DAY]);
}

/// A pass that dies after writing a file has left the disk ahead of the
/// last stamp. If upstream then returns to the stamped tree, the channel
/// must still be looked at — the stamp no longer describes what is here.
#[test]
fn an_interrupted_pass_takes_the_old_stamp_off_first() {
    const DAY_24_BLOB: &str = "ceff745734c9524cae819fef9b4157b1277a66c0";
    let dir = tempfile::tempdir().unwrap();
    let adapter = archive_adapter(dir.path(), &["pq-el"]);
    let (mut web, _) = archive_web();
    let (_, advanced) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    let synced = advanced.unwrap();

    // A push changes two days; the pass writes the first and dies on the second.
    let listing = fixture_text("discord_channel_tree.json");
    assert!(listing.contains(DAY_24_BLOB));
    let pushed = listing.replace(DAY_24_BLOB, "1111aaaa").replace(DAY_25_BLOB, "0000beef");
    let (mut web, _) = archive_web_at("fed999", "aaaa1111", &pushed);
    web.texts.remove(&raw_url("fed999", DAY_25));
    assert!(adapter.sync(&mut web, &everything(), &synced).is_err());

    // Upstream is back at the tree we last stamped.
    let (mut web, requests) = archive_web_at("fed998", EL_TREE, &listing);
    let (stats, _) = adapter.sync(&mut web, &everything(), &synced).unwrap();
    assert_eq!(day_file_requests(&requests), [raw_url("fed998", DAY_24)]);
    assert_eq!((stats.updated, stats.skipped), (1, 2));
}

/// GitHub answers a spent unauthenticated quota with a 403. "HTTP 403" on
/// its own reads like a permissions problem and says nothing about waiting.
#[test]
fn a_spent_api_quota_is_named_as_such() {
    struct OutOfQuota;
    impl Fetcher for OutOfQuota {
        fn get_json(&mut self, url: &str) -> Result<Value, FetchError> {
            Err(FetchError::Shape(format!("unexpected get_json({url})")))
        }
        fn get_text(&mut self, url: &str) -> Result<String, FetchError> {
            if url.starts_with("https://api.github.com/") {
                return Err(FetchError::Status { url: url.to_string(), status: 403 });
            }
            Ok(fixture_text("commits.atom"))
        }
        fn get_bytes(&mut self, url: &str) -> Result<Vec<u8>, FetchError> {
            Err(FetchError::Shape(format!("unexpected get_bytes({url})")))
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let adapter = archive_adapter(dir.path(), &["pq-el"]);
    let err = adapter
        .sync(&mut OutOfQuota, &everything(), &SyncState::default())
        .unwrap_err()
        .to_string();
    assert!(err.contains("60 unauthenticated API requests an hour"), "{err}");
    assert!(err.contains("resumes"), "{err}");

    // A 429 reaches the adapter differently: the client retries it, then
    // reports the retries as exhausted. Same cause, same explanation.
    struct Throttled;
    impl Fetcher for Throttled {
        fn get_json(&mut self, url: &str) -> Result<Value, FetchError> {
            Err(FetchError::Shape(format!("unexpected get_json({url})")))
        }
        fn get_text(&mut self, url: &str) -> Result<String, FetchError> {
            if url.starts_with("https://api.github.com/") {
                return Err(FetchError::RetriesExhausted {
                    url: url.to_string(),
                    attempts: 5,
                    last_error: "HTTP 429".into(),
                });
            }
            Ok(fixture_text("commits.atom"))
        }
        fn get_bytes(&mut self, url: &str) -> Result<Vec<u8>, FetchError> {
            Err(FetchError::Shape(format!("unexpected get_bytes({url})")))
        }
    }
    let err = adapter
        .sync(&mut Throttled, &everything(), &SyncState::default())
        .unwrap_err()
        .to_string();
    assert!(err.contains("HTTP 429"), "{err}");
    assert!(err.contains("60 unauthenticated API requests an hour"), "{err}");
}

/// Relay bots carry other people's messages, each prefixed with the
/// speaker's name. Credited to the bot, a bridged day is one participant
/// talking to itself.
#[test]
fn bridged_messages_are_credited_to_the_people_who_wrote_them() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = archive_adapter(dir.path(), &["pq-el"]);
    let channel = dir.path().join("files/pq-el");
    fs::create_dir_all(&channel).unwrap();
    let day = channel.join("2021-04-09.json");
    fs::write(
        &day,
        r#"[
          {"author": "bridge-bot", "content": "<potuz0> No that obviously doesn't work for ssz",
           "created_at": "2021-04-09T14:02:10+00:00"},
          {"author": "bridge-bot", "content": "<potuz0> unless we change the type",
           "created_at": "2021-04-09T14:02:40+00:00"},
          {"author": "eth2_gitter_bot", "content": "<vbuterin> agreed, see <@755590043632140352>",
           "created_at": "2021-04-09T14:05:00+00:00"},
          {"author": "bridge-bot", "content": "<corcoranwill>", "created_at": "2021-04-09T14:06:00+00:00"},
          {"author": "bridge-bot", "content": "bridge restarted", "created_at": "2021-04-09T14:07:00+00:00"},
          {"author": "lightclient", "content": "<T> is the generic here", "created_at": "2021-04-09T14:08:00+00:00"}
        ]"#,
    )
    .unwrap();
    let doc = &adapter.parse_file(&day).unwrap()[0];
    assert_eq!(
        doc.content,
        "**potuz0** · 14:02\nNo that obviously doesn't work for ssz\n\nunless we change the type\n\n\
         **vbuterin** · 14:05\nagreed, see @user\n\n\
         **bridge-bot** · 14:07\nbridge restarted\n\n\
         **lightclient** · 14:08\n<T> is the generic here"
    );
    assert_eq!(
        doc.meta["participants"],
        serde_json::json!(["potuz0", "vbuterin", "bridge-bot", "lightclient"])
    );
    // The bare relayed name carried nothing to keep.
    assert_eq!(doc.meta["messages"], 5);
    // And the document says some of its names came across a bridge.
    assert_eq!(doc.meta["bridges"], serde_json::json!(["bridge-bot", "eth2_gitter_bot"]));

    // A day with no relayed message says nothing about bridges.
    let plain = channel.join("2021-04-10.json");
    fs::write(&plain, r#"[{"author": "a", "content": "hi", "created_at": "2021-04-10T10:00:00+00:00"}]"#).unwrap();
    assert!(!adapter.parse_file(&plain).unwrap()[0].meta.contains_key("bridges"));
}

const FORKCAST: &str = "https://forkcast.org";

/// The three indexes: where the site serves each, the fixture standing in
/// for it, the name it is kept under, and the key holding its records.
const FORKCAST_INDEXES: [(&str, &str, &str, &str); 3] = [
    ("/search-light.json", "forkcast_search_light.json", "search-light.json", "calls"),
    ("/api/eips.json", "forkcast_eips.json", "eips.json", "eips"),
    ("/api/upgrades.json", "forkcast_upgrades.json", "upgrades.json", "upgrades"),
];

fn forkcast_adapter(data_dir: &Path) -> ForkcastAdapter {
    ForkcastAdapter {
        source_id: "forkcast".into(),
        base_url: FORKCAST.into(),
        data_dir: data_dir.to_path_buf(),
    }
}

fn forkcast_web() -> FakeWeb {
    let mut web = FakeWeb::default();
    for (path, fixture, _, _) in FORKCAST_INDEXES {
        web.texts.insert(format!("{FORKCAST}{path}"), fixture_text(fixture));
    }
    web
}

fn synced_forkcast(data_dir: &Path) -> ForkcastAdapter {
    let adapter = forkcast_adapter(data_dir);
    adapter
        .sync(&mut forkcast_web(), &everything(), &SyncState::default())
        .unwrap();
    adapter
}

/// A sync is three requests whatever is on disk, and a file is rewritten
/// only when its records changed. The site stamps two of the three with its
/// build time on every deploy; that alone is not a change, or every sync
/// would report one.
#[test]
fn a_forkcast_sync_is_three_requests_and_rewrites_only_what_changed() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = forkcast_adapter(dir.path());
    assert!(adapter.raw_files().is_err(), "unsynced reads as an error, like the other kinds");
    assert!(!adapter.mirror_complete());

    let mut web = forkcast_web();
    let requests = Rc::clone(&web.requests);
    let (stats, advanced) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    assert_eq!((stats.fetched, stats.updated, stats.skipped), (3, 0, 0));
    assert!(advanced.is_none(), "there is no checkpoint to advance");
    assert_eq!(
        *requests.borrow(),
        FORKCAST_INDEXES.map(|(path, ..)| format!("{FORKCAST}{path}"))
    );
    assert_eq!(
        adapter.raw_files().unwrap(),
        ["eips.json", "search-light.json", "upgrades.json"].map(|name| dir.path().join(name))
    );
    assert!(adapter.mirror_complete());

    // The same records again: asked for, not rewritten.
    let mut web = forkcast_web();
    let requests = Rc::clone(&web.requests);
    let (stats, _) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    assert_eq!((stats.fetched, stats.updated, stats.skipped), (0, 0, 3));
    assert_eq!(requests.borrow().len(), 3);

    // A redeploy: a new build stamp, and the JSON laid out differently.
    let held = fs::read_to_string(dir.path().join("eips.json")).unwrap();
    let mut web = forkcast_web();
    for (path, fixture, _, _) in FORKCAST_INDEXES {
        let mut index: Value = serde_json::from_str(&fixture_text(fixture)).unwrap();
        index["generatedAt"] = "2031-01-01T00:00:00.000Z".into();
        web.texts.insert(format!("{FORKCAST}{path}"), index.to_string());
    }
    let (stats, _) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    assert_eq!((stats.fetched, stats.updated, stats.skipped), (0, 0, 3));
    assert_eq!(fs::read_to_string(dir.path().join("eips.json")).unwrap(), held);

    // A record changed: that file, and only that file.
    let mut web = forkcast_web();
    let edited = fixture_text("forkcast_eips.json")
        .replace("FOCIL empowers multiple validators", "FOCIL empowers a committee of validators");
    web.texts.insert(format!("{FORKCAST}/api/eips.json"), edited);
    let (stats, _) = adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();
    assert_eq!((stats.fetched, stats.updated, stats.skipped), (0, 1, 2));
    let docs = adapter.parse_file(&dir.path().join("eips.json")).unwrap();
    assert!(docs.iter().any(|doc| doc.content.contains("a committee of validators")));
}

/// Each file is the whole of what the source says on its subject, and the
/// index deletes documents a file no longer yields. So a reply that is not
/// the index — the site's HTML shell from a moved endpoint, an error body, a
/// build that published an empty list — must never replace the copy held.
#[test]
fn a_forkcast_sync_refuses_a_reply_that_is_not_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = synced_forkcast(dir.path());

    for (path, fixture, name, list) in FORKCAST_INDEXES {
        for body in [
            "<!DOCTYPE html><html><body>Page not found</body></html>".to_string(),
            "\u{feff}\n <html lang=\"en\"><body>shell</body></html>".to_string(),
            String::new(),
            "Not Found".to_string(),
            "{\"error\":\"not found\"}".to_string(),
            format!("{{\"{list}\": []}}"),
            format!("{{\"{list}\": {{}}}}"),
        ] {
            let mut web = forkcast_web();
            web.texts.insert(format!("{FORKCAST}{path}"), body.clone());
            let result = adapter.sync(&mut web, &everything(), &SyncState::default());
            let err = result.err().unwrap_or_else(|| panic!("{path} accepted {body:?}"));
            assert!(
                err.to_string().contains(&format!("did not return Forkcast's `{list}` index")),
                "{path} {body:?}: {err}"
            );
        }
        assert_eq!(
            fs::read_to_string(dir.path().join(name)).unwrap(),
            fixture_text(fixture),
            "what was on disk is untouched"
        );
    }
}

/// Still JSON, still a list of records — and no longer what this adapter
/// reads. Almost every field below the list is optional, so a renamed one
/// parses without complaint into no documents at all, which the index would
/// take for "all removed upstream"; and one record of the wrong shape fails
/// its whole file. A sync reads its replies into documents before keeping
/// any of them, so both are refused while the last good copy is still the
/// one on disk.
#[test]
fn a_forkcast_sync_refuses_an_index_it_cannot_read_into_documents() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = synced_forkcast(dir.path());
    let fixture = |name: &str| -> Value { serde_json::from_str(&fixture_text(name)).unwrap() };

    // One action item owned by two teams, as a list where a name was.
    let mut one_bad_record = fixture("forkcast_search_light.json");
    assert_eq!(one_bad_record["calls"][0]["path"], "acde/250");
    let entry = one_bad_record["calls"][0]["entries"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|entry| entry["kind"] == "action")
        .unwrap();
    entry["owner"] = serde_json::json!(["CL teams", "EL teams"]);

    let renamed = |name: &str, field: &str, to: &str| {
        let text = fixture_text(name);
        assert!(text.contains(&format!("\"{field}\":")), "{name} has no {field}");
        text.replace(&format!("\"{field}\":"), &format!("\"{to}\":"))
    };

    for (path, body, list, why) in [
        (
            "/search-light.json",
            one_bad_record.to_string(),
            "calls",
            "`calls` record 1 (acde/250) does not fit: invalid type: sequence, expected a string",
        ),
        (
            "/search-light.json",
            renamed("forkcast_search_light.json", "entries", "items"),
            "calls",
            "3 calls, none with a summary in the fields it reads",
        ),
        // Prose still makes documents of these; what is gone is every EIP's
        // standing, and with it each upgrade's list.
        (
            "/api/eips.json",
            renamed("forkcast_eips.json", "forkRelationships", "forks"),
            "upgrades",
            "upgrades none of which an EIP record names as its fork — a field renamed here or in the EIP index",
        ),
        (
            "/api/eips.json",
            renamed("forkcast_eips.json", "title", "name"),
            "eips",
            "`eips` record 1 (1) does not fit: missing field `title`",
        ),
        (
            "/api/upgrades.json",
            renamed("forkcast_upgrades.json", "id", "slug"),
            "upgrades",
            "`upgrades` record 1 does not fit: missing field `id`",
        ),
    ] {
        let mut web = forkcast_web();
        web.texts.insert(format!("{FORKCAST}{path}"), body);
        // A good reply in the same sync, with a change in it worth keeping:
        // the three are one build of the site, kept or refused together.
        if path != "/api/eips.json" {
            let edited = fixture_text("forkcast_eips.json")
                .replace("FOCIL empowers multiple validators", "FOCIL empowers a committee of validators");
            web.texts.insert(format!("{FORKCAST}/api/eips.json"), edited);
        }
        let err = adapter
            .sync(&mut web, &everything(), &SyncState::default())
            .err()
            .unwrap_or_else(|| panic!("{path} accepted: {why}"))
            .to_string();
        assert!(err.contains(&format!("did not return Forkcast's `{list}` index")), "{err}");
        assert!(err.contains(why), "{err}");
        assert!(err.contains("nothing on disk was changed"), "{err}");
        for (_, fixture, name, _) in FORKCAST_INDEXES {
            assert_eq!(
                fs::read_to_string(dir.path().join(name)).unwrap(),
                fixture_text(fixture),
                "{path}: {name} was rewritten"
            );
        }
    }

    // And on a first sync there is no slice of the source left behind.
    let fresh = tempfile::tempdir().unwrap();
    let adapter = forkcast_adapter(fresh.path());
    let mut web = forkcast_web();
    web.texts.insert(
        format!("{FORKCAST}/api/upgrades.json"),
        renamed("forkcast_upgrades.json", "id", "slug"),
    );
    assert!(adapter.sync(&mut web, &everything(), &SyncState::default()).is_err());
    assert!(adapter.raw_files().is_err(), "a refused first sync kept something");
}

/// A byte-order mark in front of a reply is not part of its JSON. Kept on
/// disk it would make the held copy unreadable to the comparison, and every
/// sync after it a rewrite reported as a change.
#[test]
fn a_forkcast_reply_with_a_byte_order_mark_is_the_same_reply() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = forkcast_adapter(dir.path());
    let marked = || {
        let mut web = FakeWeb::default();
        for (path, fixture, _, _) in FORKCAST_INDEXES {
            web.texts
                .insert(format!("{FORKCAST}{path}"), format!("\u{feff}{}", fixture_text(fixture)));
        }
        web
    };
    let (stats, _) = adapter.sync(&mut marked(), &everything(), &SyncState::default()).unwrap();
    assert_eq!((stats.fetched, stats.updated, stats.skipped), (3, 0, 0));
    let (stats, _) = adapter.sync(&mut marked(), &everything(), &SyncState::default()).unwrap();
    assert_eq!((stats.fetched, stats.updated, stats.skipped), (0, 0, 3));
    // Nor is it a change when the mark comes and goes.
    let (stats, _) = adapter
        .sync(&mut forkcast_web(), &everything(), &SyncState::default())
        .unwrap();
    assert_eq!((stats.fetched, stats.updated, stats.skipped), (0, 0, 3));
    assert_eq!(adapter.parse_file(&dir.path().join("search-light.json")).unwrap().len(), 2);
}

/// A sync keeps all three files or none, so a mirror short of one is a
/// write that failed partway or a file removed by hand. What is there is
/// still indexable where it stands alone; the adapter just says the mirror
/// is not whole, which is what keeps the deletion pass away from it.
#[test]
fn a_forkcast_mirror_missing_a_file_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = synced_forkcast(dir.path());
    fs::remove_file(dir.path().join("eips.json")).unwrap();

    assert!(!adapter.mirror_complete());
    assert_eq!(
        adapter.raw_files().unwrap(),
        ["search-light.json", "upgrades.json"].map(|name| dir.path().join(name))
    );
    assert_eq!(adapter.parse_file(&dir.path().join("search-light.json")).unwrap().len(), 2);
    // An upgrade lists its EIPs and is dated by their stage changes.
    // Without the EIP index that is an error, not a set of documents with
    // no list and no date.
    assert!(adapter.parse_file(&dir.path().join("upgrades.json")).is_err());

    // And the other way about: an EIP's undated standing is dated by its
    // upgrade, so without the upgrades it is an error, not older dates.
    let dir = tempfile::tempdir().unwrap();
    let adapter = synced_forkcast(dir.path());
    fs::remove_file(dir.path().join("upgrades.json")).unwrap();
    assert!(!adapter.mirror_complete());
    assert!(adapter.parse_file(&dir.path().join("eips.json")).is_err());

    let stray = dir.path().join("calls.json");
    fs::write(&stray, "{\"calls\": []}").unwrap();
    let err = adapter.parse_file(&stray).unwrap_err();
    assert!(err.to_string().contains("not one of Forkcast's indexes"), "{err}");
}

/// A call is one document, cited at its page and dated by the call. What
/// was decided leads: it is what a call is looked up for. The recording
/// offsets every entry carries are left behind.
#[test]
fn a_forkcast_call_is_one_document_with_its_decisions_first() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = synced_forkcast(dir.path());
    let docs = adapter.parse_file(&dir.path().join("search-light.json")).unwrap();
    let ids: Vec<&str> = docs.iter().map(|doc| doc.id.as_str()).collect();
    assert_eq!(ids, ["forkcast/calls/acde/250", "forkcast/calls/acdt/087"]);

    let call = &docs[0];
    assert_eq!(call.source, "forkcast");
    assert_eq!(call.url, "https://forkcast.org/calls/acde/250");
    assert_eq!(call.title, "ACDE #250 - December 3, 2026");
    assert_eq!(call.published, "2026-12-03T00:00:00Z");
    assert_eq!(call.author, None, "a generated summary has no author to name");

    let body = &call.content;
    assert!(
        body.starts_with(
            "## Key decisions\n\n\
             - Glamsterdam mainnet target: January 26, 2027 (epoch 505600), contingent on clean Hoodi fork\n\
             - All 6 EL clients prefer removing FOCIL from Hegota; the formal decision is for ACDC next week\n\n\
             ## Targets\n\n- Hoodi fork — December 15, 2026\n\n\
             ## Action items\n\n\
             - CL teams: post Heze (CL) scope thoughts on Ben's R&D Discord post by Tuesday ahead of ACDC \
             — owner: CL client teams\n\n\
             ## Highlights\n\n### Fork status and schedule\n\n\
             - Hoodi fork December 15; missing Reth (EL) and Prysm/Grandine (CL) releases\n\
             - Glamsterdam mainnet penciled in January 26, 2027 (epoch 505600); confirmed post-Hoodi success\n\n\
             ### Hegota scope\n\n- FOCIL champions"
        ),
        "{body}"
    );
    // A note's text opens by repeating its heading; the document says it once.
    assert!(
        body.contains("\n\n## Notes\n\n### New ACDE Facilitators\n\nToni Wahrstaetter and Marc (wolovim)"),
        "{body}"
    );
    assert_eq!(body.matches("New ACDE Facilitators").count(), 1, "{body}");
    assert!(!body.contains("00:11:26"), "a recording offset survived:\n{body}");
}

/// A call held together with a breakout is in the index twice, under one
/// path — and so one page. Both parts are the one document that page gets,
/// the call leading whichever the file lists first.
#[test]
fn a_forkcast_breakout_joins_the_document_of_its_call() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = synced_forkcast(dir.path());
    let listed: Value = serde_json::from_str(&fixture_text("forkcast_search_light.json")).unwrap();
    let acdt: Vec<&Value> = listed["calls"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|call| call["path"] == "acdt/087")
        .collect();
    assert_eq!(acdt.len(), 2);
    assert_eq!(acdt[0]["breakout"], "cl", "the fixture lists the breakout first");

    let docs = adapter.parse_file(&dir.path().join("search-light.json")).unwrap();
    let call = &docs[1];
    assert_eq!(call.id, "forkcast/calls/acdt/087");
    assert_eq!(call.title, "ACDT #87 - July 13, 2026");
    assert_eq!(call.url, "https://forkcast.org/calls/acdt/087");
    let body = &call.content;
    assert!(body.starts_with("## Highlights\n\n### Fork status and schedule\n\n- Glamsterdam devnet-6"), "{body}");
    assert!(
        body.contains(
            "\n\n# ACDT #87 - CL Breakout - July 13, 2026\n\n\
             ## Key decisions\n\n- Skip-slot head reward behavior kept as originally designed"
        ),
        "{body}"
    );
    assert!(
        body.ends_with("- Review and approve consensus-specs PRs #5442 and #5443 — owner: CL teams"),
        "{body}"
    );
}

/// Most of the EIP index is metadata copied from the EIPs themselves, which
/// the corpus already holds as specifications. A record becomes a document
/// only when Forkcast adds something: where the EIP stands in an upgrade,
/// or its own account of it.
#[test]
fn a_forkcast_eip_record_is_a_document_only_when_it_says_something() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = synced_forkcast(dir.path());
    let docs = adapter.parse_file(&dir.path().join("eips.json")).unwrap();
    let ids: Vec<&str> = docs.iter().map(|doc| doc.id.as_str()).collect();
    assert_eq!(
        ids,
        ["4762", "7702", "7805", "7928", "8141"].map(|n| format!("forkcast/eips/{n}")),
        "EIP-1 is in the index with nothing but its metadata"
    );

    let focil = &docs[2];
    assert_eq!(focil.url, "https://forkcast.org/eips/7805");
    // Not the specification's title: a different document about the same EIP.
    assert_eq!(
        focil.title,
        "EIP-7805: Fork-choice enforced Inclusion Lists (FOCIL) — upgrade status"
    );
    assert_eq!(focil.author, None, "the record's authors wrote the EIP, not this");
    // The day its standing last changed, which is what the record is for.
    assert_eq!(focil.published, "2026-12-10T00:00:00Z");

    let body = &focil.content;
    assert!(
        body.starts_with(
            "Allow a committee of validators to force-include a set of transactions in every \
             execution payload\n\n\
             ## Upgrade inclusion\n\n\
             ### Glamsterdam: Declined for Inclusion (DFI)\n\n\
             Was a headliner candidate for this upgrade. Champions: Jihoon Song, soispoke.\n\n\
             - Considered for Inclusion (CFI)\n\
             - Declined for Inclusion (DFI) — 2025-12-11, ACDC #171\n\n"
        ),
        "{body}"
    );
    assert!(
        body.contains(
            "### Hegota: Declined for Inclusion (DFI)\n\n\
             Headliner for this upgrade. Champions: Jihoon Song, soispoke.\n\n\
             - Considered for Inclusion (CFI) — 2025-12-11, ACDC #171\n\
             - Scheduled for Inclusion (SFI) — 2026-02-19, ACDC #175\n\
             - Declined for Inclusion (DFI) — 2026-12-10, ACDC #193\n\n\
             Presentations:\n\
             - Headliner proposal — 2026-01-27: https://ethereum-magicians.org/t/hegota-headliner-proposal-focil-eip-7805/27604\n\
             - Headliner presentation — 2026-02-05, ACDC #174\n\n"
        ),
        "{body}"
    );
    assert!(body.contains("\n\n## In plain terms\n\nFOCIL empowers multiple validators"), "{body}");
    assert!(body.contains("\n\n## Benefits\n\n- Provides strong censorship resistance guarantees\n"), "{body}");
    assert!(body.contains("\n\n## Stakeholder impacts\n\n- End users: Strong protection"), "{body}");
    assert!(body.contains("\n- Execution-layer clients: "), "{body}");
    assert!(body.contains("\n\n## North star alignment\n\n- Scale L1: "), "{body}");
    // Who vetted the prose is the reader's to know. Most of it: nobody yet.
    assert!(body.ends_with("\n\nForkcast reviewer: bot"), "{body}");
    // A champion's name is part of the record; their handle is theirs.
    assert!(fixture_text("forkcast_eips.json").contains("jih2nn"));
    assert!(!body.contains("jih2nn"), "{body}");

    // An inclusion recorded before Forkcast kept dates. Not the day the EIP
    // was created (2024-05-07), a year before what the record states: the
    // day Pectra activated, by which it was certainly so.
    let set_code = &docs[1];
    assert_eq!(set_code.published, "2025-05-07T00:00:00Z");
    assert!(set_code.content.contains("### Pectra: Included\n\n- Included\n\n"), "{}", set_code.content);

    // The same in an upgrade still ahead has no such bound. Nothing dates
    // it but the EIP — known to be early, and not guessed at.
    let access_lists = &docs[3];
    assert!(
        access_lists.content.contains("### Glamsterdam: Scheduled for Inclusion (SFI)\n\n"),
        "{}",
        access_lists.content
    );
    assert_eq!(access_lists.published, "2025-03-31T00:00:00Z");

    // Prose and no standing in any upgrade: no inclusion section to show,
    // and nothing to date it by but the EIP.
    let stateless = &docs[0];
    assert_eq!(stateless.published, "2022-02-03T00:00:00Z");
    assert!(!stateless.content.contains("## Upgrade inclusion"), "{}", stateless.content);
    assert!(stateless.content.contains("## In plain terms\n\n"), "{}", stateless.content);

    assert!(docs[3].content.contains("\n\n## Supporting documents\n\n- "), "{}", docs[3].content);
}

/// An upgrade's document is what its page shows: status, activation, and
/// which EIPs stand where — the last joined in from the EIP index. That join
/// is also the date of an upgrade that has not shipped: the file's only
/// timestamp is the site's build time, so its scope's last change is used.
#[test]
fn a_forkcast_upgrade_lists_its_eips_and_is_dated_by_its_scope() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = synced_forkcast(dir.path());
    let docs = adapter.parse_file(&dir.path().join("upgrades.json")).unwrap();
    let ids: Vec<&str> = docs.iter().map(|doc| doc.id.as_str()).collect();
    assert_eq!(
        ids,
        ["the-merge", "pectra", "fusaka", "glamsterdam", "hegota"].map(|id| format!("forkcast/upgrade/{id}"))
    );

    // Shipped: dated by its activation. No page of its own on the site.
    let merge = &docs[0];
    assert_eq!(merge.title, "The Merge");
    assert_eq!(merge.url, "https://forkcast.org/upgrades");
    assert_eq!(merge.published, "2022-09-15T00:00:00Z");
    assert!(merge.content.ends_with("Status: Live.\nActivated on mainnet: Sep 15, 2022."), "{}", merge.content);

    let pectra = &docs[1];
    assert_eq!(pectra.published, "2025-05-07T00:00:00Z");
    assert!(
        pectra.content.contains("## EIPs by inclusion stage\n\n### Included\n\n- EIP-7702: "),
        "{}",
        pectra.content
    );

    let fusaka = &docs[2];
    assert_eq!(fusaka.url, "https://forkcast.org/upgrade/fusaka");
    assert_eq!(fusaka.published, "2025-12-03T00:00:00Z");
    assert!(
        fusaka.content.ends_with(
            "Status: Live.\n\
             Activated on mainnet: Dec 3, 2025 (block 23935694, epoch 411392, slot 13164544).\n\
             Highlights: PeerDAS (EIP-7594), gas limit increase, introduce BPOs."
        ),
        "{}",
        fusaka.content
    );

    // Not shipped: FOCIL's decline on 2025-12-11 is the last dated change
    // among its EIPs here (EIP-7928's scheduling carries no date).
    let glamsterdam = &docs[3];
    assert_eq!(glamsterdam.title, "Glamsterdam Upgrade");
    assert_eq!(glamsterdam.url, "https://forkcast.org/upgrade/glamsterdam");
    assert_eq!(glamsterdam.published, "2025-12-11T00:00:00Z");
    let body = &glamsterdam.content;
    // The estimate keeps the site's own caveat attached to it, and one more:
    // it moves without any EIP changing stage, so it is not an estimate "as
    // of" the date above, which is how a projection is otherwise read.
    assert!(
        body.contains(
            "Status: Upcoming.\n\
             Mainnet activation: TBD.\n\
             Projected mainnet activation: 2027-01-26 — Forkcast's current planning estimate, \
             not an announced date. Forkcast does not say when it made this estimate; this \
             record's date is the day the upgrade's EIP list last changed, which can be earlier.\n\
             Hardfork meta thread: https://ethereum-magicians.org/t/eip-7773-glamsterdam-network-upgrade-meta-thread/21195\n\n\
             ## EIPs by inclusion stage\n\n\
             ### Scheduled for Inclusion (SFI)\n\n\
             - EIP-7928: Block-Level Access Lists (headliner)\n\n\
             ### Declined for Inclusion (DFI)\n\n\
             - EIP-7805: Fork-choice enforced Inclusion Lists (FOCIL)\n\n\
             ## Client team perspectives\n\n\
             - Besu (EL) — headliner view: https://hackmd.io/@RoboCopsGoneMad/Ski-5cHLge; \
             candidate EIPs: https://hackmd.io/@RoboCopsGoneMad/GlamTiers\n"
        ),
        "{body}"
    );
    assert!(!body.contains("EIP-8141"), "another upgrade's EIP:\n{body}");

    // The record names the fork "Hegota"; the upgrade is "Hegotá", id "hegota".
    let hegota = &docs[4];
    assert_eq!(hegota.title, "Hegotá Upgrade");
    assert_eq!(hegota.published, "2026-12-10T00:00:00Z");
    assert!(
        hegota.content.contains(
            "### Scheduled for Inclusion (SFI)\n\n- EIP-8141: Frame Transaction (headliner)\n\n\
             ### Declined for Inclusion (DFI)\n\n- EIP-7805: Fork-choice enforced Inclusion Lists (FOCIL) (headliner)"
        ),
        "{}",
        hegota.content
    );
}

/// An upgrade listed before any of its EIPs has a dated standing has
/// nothing to be dated by, and a result with no date cannot be weighed
/// against the ones it disagrees with. It is left out until it has one —
/// and it is no reason to refuse the rest.
#[test]
fn a_forkcast_upgrade_with_nothing_to_date_it_by_waits() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = forkcast_adapter(dir.path());
    let mut listed: Value = serde_json::from_str(&fixture_text("forkcast_upgrades.json")).unwrap();
    listed["upgrades"].as_array_mut().unwrap().push(serde_json::json!({
        "id": "i-star",
        "name": "The upgrade after Hegotá",
        "status": "Planning",
        "activationDateLabel": "TBD",
        "projectedActivation": "2028-01-12"
    }));
    let mut web = forkcast_web();
    web.texts.insert(format!("{FORKCAST}/api/upgrades.json"), listed.to_string());
    adapter.sync(&mut web, &everything(), &SyncState::default()).unwrap();

    let docs = adapter.parse_file(&dir.path().join("upgrades.json")).unwrap();
    assert_eq!(docs.len(), 5);
    assert!(docs.iter().all(|doc| !doc.published.is_empty() && !doc.id.ends_with("/i-star")));
}
