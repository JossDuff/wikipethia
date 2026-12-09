//! FTS5 search tests over real fixtures (no network — hard rule).

use std::fs;
use std::path::Path;

use wikipethia_core::{Document, SearchFilter, Store, parse_topic};
use serde_json::{Map, Value};

const BASE: &str = "https://ethresear.ch";

fn fixture(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    serde_json::from_str(&fs::read_to_string(&path).expect("fixture exists"))
        .expect("fixture parses")
}

/// In-memory store loaded with topics 426 (Minimal Viable Plasma, 144 posts)
/// and 20660 (prediction-market derivatives, MathJax-heavy).
fn store() -> Store {
    let mut store = Store::open_in_memory().unwrap();
    for name in ["topic_426.json", "topic_20660.json"] {
        let docs = parse_topic(&fixture(name), "ethresearch", BASE).unwrap();
        store.upsert(&docs).unwrap();
    }
    store
}

fn doc(id: &str, content: &str) -> Document {
    Document {
        id: id.to_string(),
        source: "test".to_string(),
        url: format!("https://example.org/{id}"),
        title: "A test document".to_string(),
        author: Some("tester".to_string()),
        published: "2024-01-01T00:00:00Z".to_string(),
        content: content.to_string(),
        meta: Map::new(),
    }
}

#[test]
fn title_phrase_ranks_the_topic_first() {
    let store = store();
    let hits = store.search("prediction market derivatives", 10).unwrap();
    assert!(!hits.is_empty());
    assert_eq!(
        hits[0].title,
        "Manipulation-Resistant Prediction Market Derivatives with Language Models"
    );
}

#[test]
fn author_name_query_surfaces_that_author() {
    let store = store();
    let hits = store.search("vbuterin", 5).unwrap();
    assert!(!hits.is_empty());
    for hit in &hits {
        assert_eq!(hit.author.as_deref(), Some("vbuterin"), "{}", hit.doc_id);
    }
}

#[test]
fn results_carry_the_retrieval_invariants() {
    let store = store();
    for hit in store.search("plasma exit", 10).unwrap() {
        assert!(hit.url.starts_with("https://ethresear.ch/t/"));
        assert!(hit.published.ends_with('Z'));
        assert!(!hit.title.is_empty());
        assert!(hit.score.is_finite());
    }
}

#[test]
fn results_are_one_per_document() {
    let store = store();
    // "plasma" hits many chunks of the long first post; doc_ids must be unique.
    let hits = store.search("plasma", 10).unwrap();
    assert!(hits.len() > 1);
    let mut ids: Vec<&str> = hits.iter().map(|h| h.doc_id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), hits.len(), "same document surfaced twice");
}

#[test]
fn reply_floods_collapse_to_two_docs_per_thread() {
    let store = store();
    // Topic 426 has 144 posts, every one titled "Minimal Viable Plasma".
    // Without the per-thread cap they occupy the whole ranking.
    let hits = store.search("plasma", 10).unwrap();
    let from_426 = hits
        .iter()
        .filter(|h| h.title.contains("Minimal Viable Plasma"))
        .count();
    assert!(from_426 > 0, "the thread must still surface");
    assert!(from_426 <= 2, "one thread flooded the ranking: {from_426} hits");
}

#[test]
fn distinct_titles_within_one_source_are_not_capped() {
    let mut store = Store::open_in_memory().unwrap();
    // Three distinct-title docs from ONE source: a cap keyed on source alone
    // (rather than source + title) would silently drop the third, and a
    // `limit` cut must still land between distinct titles.
    let docs: Vec<Document> = (1..=3)
        .map(|n| {
            let mut d = doc(&format!("test/{n}"), "the shared frobnak subject");
            d.title = format!("Frobnak proposal {n}");
            d
        })
        .collect();
    store.upsert(&docs).unwrap();
    assert_eq!(store.search("frobnak", 10).unwrap().len(), 3);
    assert_eq!(store.search("frobnak", 2).unwrap().len(), 2);
}

#[test]
fn same_title_across_sources_is_not_collapsed() {
    let mut store = Store::open_in_memory().unwrap();
    // An EIP and its forum discussion legitimately share a title; the
    // per-thread cap keys on source so both must survive.
    let mut spec = doc("eips/eip-9999", "zorquat spec text");
    spec.title = "EIP-9999: Zorquat".to_string();
    spec.source = "eips".to_string();
    let mut thread = doc("ethmagicians/post/1", "zorquat discussion text");
    thread.title = "EIP-9999: Zorquat".to_string();
    thread.source = "ethmagicians".to_string();
    store.upsert(&[spec, thread]).unwrap();
    let hits = store.search("zorquat", 10).unwrap();
    assert_eq!(hits.len(), 2, "cross-source same-title pair was collapsed");
}

#[test]
fn scope_restricts_to_an_id_prefix_without_consuming_slots() {
    let mut store = Store::open_in_memory().unwrap();
    let mut eip = doc("eips/eip-1", "the zorquat spec text");
    eip.title = "Zorquat".to_string();
    eip.source = "eips".to_string();
    let mut post = doc("ethmagicians/post/1", "zorquat forum chatter");
    post.title = "Zorquat thread".to_string();
    post.source = "ethmagicians".to_string();
    store.upsert(&[eip, post]).unwrap();

    // Unscoped sees both; a source scope sees one; a deeper prefix works;
    // a prefix matching nothing is empty, not an error.
    assert_eq!(store.search("zorquat", 10).unwrap().len(), 2);
    let hits = store.search_scoped("zorquat", SearchFilter::scoped("eips"), 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].doc_id, "eips/eip-1");
    let hits = store.search_scoped("zorquat", SearchFilter::scoped("ethmagicians/post/"), 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(store.search_scoped("zorquat", SearchFilter::scoped("ethresearch"), 10).unwrap().is_empty());
}

#[test]
fn docs_containing_is_exact_and_source_bounded() {
    let mut store = Store::open_in_memory().unwrap();
    let mut spec = doc("eips/eip-1", "| `MAX_WIDGET_BALANCE` | `Gwei(7)` |");
    spec.source = "eips".to_string();
    let mut chatter = doc("test/1", "someone said max_widget_balance in lowercase");
    chatter.source = "test".to_string();
    store.upsert(&[spec, chatter]).unwrap();

    let sources = vec!["eips".to_string(), "test".to_string()];
    // Case-sensitive verbatim match — the lowercase mention doesn't count.
    let docs = store.docs_containing("MAX_WIDGET_BALANCE", &sources).unwrap();
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].id, "eips/eip-1");
    // Source-bounded: the same needle outside the source set is invisible.
    assert!(store
        .docs_containing("MAX_WIDGET_BALANCE", &["test".to_string()])
        .unwrap()
        .is_empty());
    // Degenerate inputs are empty, not errors.
    assert!(store.docs_containing("", &sources).unwrap().is_empty());
    assert!(store.docs_containing("MAX_WIDGET_BALANCE", &[]).unwrap().is_empty());
}

#[test]
fn hostile_queries_never_error() {
    let store = store();
    for query in [
        "what's EIP-4844?",
        "\"unbalanced",
        "AND OR NOT",
        "???",
        "",
        "   ",
        "a AND* (b OR c) NEAR/3 d",
    ] {
        store
            .search(query, 10)
            .unwrap_or_else(|e| panic!("query {query:?} errored: {e}"));
    }
}

#[test]
fn hyphenated_terms_match_exactly() {
    let mut store = Store::open_in_memory().unwrap();
    store
        .upsert(&[
            doc("test/1", "Blobs arrived with EIP-4844 in Dencun."),
            doc("test/2", "An unrelated post about 4844 Main Street."),
        ])
        .unwrap();
    let hits = store.search("EIP-4844", 10).unwrap();
    assert_eq!(hits[0].doc_id, "test/1", "phrase match must rank first");
}

#[test]
fn reupsert_replaces_chunks_and_fts_rows() {
    let mut store = Store::open_in_memory().unwrap();
    store
        .upsert(&[doc("test/1", "the original zorbling text")])
        .unwrap();
    assert_eq!(store.search("zorbling", 10).unwrap().len(), 1);

    store
        .upsert(&[doc("test/1", "the replacement flumphing text")])
        .unwrap();
    assert!(store.search("zorbling", 10).unwrap().is_empty());
    let hits = store.search("flumphing", 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].chunk_id, "test/1#0");
}

#[test]
fn opening_a_v1_database_backfills_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v1.sqlite");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE documents (
               id        TEXT PRIMARY KEY,
               source    TEXT NOT NULL,
               url       TEXT NOT NULL,
               title     TEXT NOT NULL,
               author    TEXT,
               published TEXT NOT NULL,
               content   TEXT NOT NULL,
               meta      TEXT NOT NULL DEFAULT '{}'
             ) STRICT;
             INSERT INTO documents VALUES (
               'ethresearch/post/1', 'ethresearch', 'https://ethresear.ch/t/x/1',
               'Old Title', 'oldauthor', '2019-01-01T00:00:00Z',
               'a wexlurb only findable after migration', '{}'
             );
             PRAGMA user_version = 1;",
        )
        .unwrap();
    }
    let store = Store::open(&path).unwrap();
    let hits = store.search("wexlurb", 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].doc_id, "ethresearch/post/1");
}

#[test]
fn limit_caps_distinct_documents() {
    let store = store();
    // "plasma" yields two docs after per-thread collapsing; limit must cut
    // below that and 0 must short-circuit.
    assert_eq!(store.search("plasma", 1).unwrap().len(), 1);
    assert!(store.search("plasma", 0).unwrap().is_empty());
}

/// Two documents for `unmatched_terms`: "technical" and "pillar" both
/// occur, never adjacent, and "validators" occurs only in the plural.
fn wording_store() -> Store {
    let mut store = Store::open_in_memory().unwrap();
    store
        .upsert(&[
            doc("test/1", "The technical committee reviewed blob duties under EIP-4844."),
            doc("test/2", "One pillar of the design is that validators stay cheap to run."),
        ])
        .unwrap();
    store
}

/// `(term, absent_words)` per unmatched term.
fn unmatched(store: &Store, query: &str) -> Vec<(String, Vec<String>)> {
    store
        .unmatched_terms(query, &[])
        .unwrap()
        .into_iter()
        .map(|u| (u.term, u.absent_words))
        .collect()
}

fn pair(term: &str, absent_words: &[&str]) -> (String, Vec<String>) {
    (term.to_string(), absent_words.iter().map(|w| w.to_string()).collect())
}

#[test]
fn unmatched_terms_names_only_the_words_no_document_contains() {
    let store = wording_store();
    assert_eq!(unmatched(&store, "technical committee duties"), []);
    assert_eq!(unmatched(&store, "technical wexlurb duties"), [pair("wexlurb", &["wexlurb"])]);
    // Repeats are one finding, whatever their case or trailing punctuation.
    assert_eq!(
        unmatched(&store, "is wexlurb technical? Wexlurb, WEXLURB. `wexlurb`"),
        [pair("wexlurb", &["wexlurb"])]
    );
}

/// The check goes through the index's own tokenizer, so it agrees with
/// search about what counts as the same word.
#[test]
fn unmatched_terms_matches_the_way_search_does() {
    let store = wording_store();
    // Stemming: only the plural is in the corpus.
    assert_eq!(unmatched(&store, "validator"), []);
    assert_eq!(unmatched(&store, "EIP-4844"), []);
    // A hyphenated identifier is one sequence: "eip" alone is everywhere and
    // must not make EIP-9999 look present. Which half is missing is named.
    assert_eq!(unmatched(&store, "EIP-9999?"), [pair("EIP-9999", &["9999"])]);
}

/// The case the notice exists for: an agent hunting an exact wording. Both
/// words are in the corpus, the phrase is not — and search, which ORs the
/// halves, returns a full page for it. No word is missing, so none is named.
#[test]
fn unmatched_terms_checks_a_quoted_phrase_as_a_phrase() {
    let store = wording_store();
    assert_eq!(unmatched(&store, "technical pillar"), []);
    assert_eq!(
        unmatched(&store, "committee \"Technical   Pillar\" design"),
        [pair("Technical Pillar", &[])]
    );
    assert_eq!(unmatched(&store, "\"technical committee\""), []);
    assert!(!store.search("\"Technical Pillar\"", 10).unwrap().is_empty());
    // Curly quotes are what a chat client or a pasted document sends.
    assert_eq!(
        unmatched(&store, "\u{201C}Technical Pillar\u{201D}"),
        [pair("Technical Pillar", &[])]
    );
}

/// Two indexed words joined by punctuation are one token to search, and
/// that token is probed as a sequence. It matched nothing, but nothing is
/// missing from the corpus — the difference between "search the parts" and
/// "look elsewhere".
#[test]
fn unmatched_terms_tells_a_joined_token_from_a_missing_word() {
    let store = wording_store();
    assert_eq!(unmatched(&store, "technical/pillar"), [pair("technical/pillar", &[])]);
    // "tester" is only in the author column, "design" only in a body.
    assert_eq!(unmatched(&store, "design:tester"), [pair("design:tester", &[])]);
    // One half really is missing: say which.
    assert_eq!(unmatched(&store, "technical/wexlurb"), [pair("technical/wexlurb", &["wexlurb"])]);
    // A typo inside an identifier is pinned to the fragment that is wrong.
    assert_eq!(
        unmatched(&store, "BLOB_DUTEIS_COMMITTEE"),
        [pair("BLOB_DUTEIS_COMMITTEE", &["DUTEIS"])]
    );
    // A missing word inside a quoted phrase is named, not hidden behind it.
    assert_eq!(
        unmatched(&store, "duties \"wexlurb committee\""),
        [pair("wexlurb committee", &["wexlurb"])]
    );
}

/// "Occurs" means as a whole index token. A hex selector written without
/// its prefix is a different token from the one the corpus holds — the
/// result says so, and the caller's wording has to be honest about it.
#[test]
fn unmatched_terms_knows_whole_tokens_not_substrings() {
    let mut store = Store::open_in_memory().unwrap();
    store
        .upsert(&[doc("test/1", "The magic value is 0x1626ba7e, returned by isValidSignature.")])
        .unwrap();
    assert_eq!(unmatched(&store, "0x1626ba7e"), []);
    assert_eq!(unmatched(&store, "1626ba7e"), [pair("1626ba7e", &["1626ba7e"])]);
}

/// One word in brackets or behind a sigil is that word: one finding, shown
/// bare, not a second entry "(in "(wexlurb)")".
#[test]
fn unmatched_terms_reports_a_wrapped_word_as_the_word() {
    let store = wording_store();
    assert_eq!(unmatched(&store, "wexlurb (wexlurb) $wexlurb"), [pair("wexlurb", &["wexlurb"])]);
    assert_eq!(unmatched(&store, "(technical)"), []);
    // A combining mark stays with its letter: decomposed "ü" is one word.
    assert_eq!(
        unmatched(&store, "Ju\u{0308}rgensen"),
        [pair("Ju\u{0308}rgensen", &["Ju\u{0308}rgensen"])]
    );
}

/// The query is caller-supplied and the probes run while the caller holds
/// the store: the work is bounded however long the query is.
#[test]
fn unmatched_terms_bounds_the_work_a_query_can_ask_for() {
    let store = wording_store();
    let many_terms: String = (0..500).map(|i| format!("zq{i} ")).collect();
    assert_eq!(store.unmatched_terms(&many_terms, &[]).unwrap().len(), 32);

    // One token of 500 joined words: the first 64 are probed, no more.
    let joined: String = (0..500).map(|i| format!("zq{i}")).collect::<Vec<_>>().join("-");
    let found = store.unmatched_terms(&joined, &[]).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].absent_words.len(), 64);

    // A long quoted sentence is still checked to its last word.
    let sentence = "\"the technical committee reviewed blob duties under one pillar of the \
                    design that validators stay cheap to wexlurb\"";
    assert_eq!(store.unmatched_terms(sentence, &[]).unwrap()[0].absent_words, ["wexlurb"]);
}

#[test]
fn unmatched_terms_only_opens_a_phrase_where_a_token_starts() {
    let store = wording_store();
    // A quote glued inside a token is punctuation; search reads these as
    // the tokens `technical"wexlurb` and `pillar"`.
    assert_eq!(
        unmatched(&store, "technical\"wexlurb pillar\""),
        [pair("technical\"wexlurb", &["wexlurb"])]
    );
    // A lone quote is punctuation too: the word is checked, and shown bare.
    assert_eq!(unmatched(&store, "\"wexlurb technical"), [pair("wexlurb", &["wexlurb"])]);
    // Brackets are not trimmed — that would unbalance an identifier.
    assert_eq!(unmatched(&store, "Wexlurb(uint256)"), [pair("Wexlurb(uint256)", &["Wexlurb", "uint256"])]);
}

#[test]
fn unmatched_terms_never_errors_on_hostile_queries() {
    let store = wording_store();
    for query in [
        "what's EIP-4844?",
        "\"unbalanced",
        "\"\" \"   \" \"???\"",
        "AND OR NOT",
        "???",
        "",
        "   ",
        "a AND* (b OR c) NEAR/3 d",
        "title:technical \"col:\"\"x\"",
        "technical\u{0}pillar \"wex\u{0}lurb\"",
    ] {
        store.unmatched_terms(query, &[]).unwrap();
        // The same NUL used to fail the search itself: SQLite reads the
        // MATCH string as a C string and found the quote unterminated.
        store.search(query, 5).unwrap();
    }
}

/// The reason exclusion lives in the store and not in whoever renders the
/// results: a search gathers a fixed number of candidates, so a loud source
/// filtered out *afterwards* has already taken the places the documents
/// behind it needed.
#[test]
fn an_excluded_source_takes_no_candidate_slots() {
    let mut store = Store::open_in_memory().unwrap();
    let mut docs: Vec<Document> = (0..60)
        .map(|day| {
            let mut chat = doc(&format!("chat/day-{day}"), "zorquat zorquat zorquat, all day");
            chat.source = "chat".to_string();
            chat.title = format!("#channel — day {day}");
            chat
        })
        .collect();
    let mut spec = doc(
        "eips/eip-1",
        &format!("The zorquat mechanism. {}", "Specification text. ".repeat(40)),
    );
    spec.source = "eips".to_string();
    spec.title = "EIP-1: The mechanism".to_string();
    docs.push(spec);
    // A source whose id merely starts the same way is a different source.
    let mut other = doc("chat2/note", "one zorquat note");
    other.source = "chat2".to_string();
    other.title = "A note".to_string();
    docs.push(other);
    store.upsert(&docs).unwrap();

    // Unfiltered, the sixty days are all anyone sees.
    let ids = |hits: Vec<wikipethia_core::SearchHit>| -> Vec<String> {
        hits.into_iter().map(|hit| hit.doc_id).collect()
    };
    let unfiltered = ids(store.search("zorquat", 10).unwrap());
    assert!(unfiltered.iter().all(|id| id.starts_with("chat/")), "{unfiltered:?}");

    let exclude = vec!["chat".to_string()];
    let mut kept = ids(store
        .search_scoped("zorquat", SearchFilter::excluding(&exclude), 10)
        .unwrap());
    kept.sort();
    assert_eq!(kept, ["chat2/note", "eips/eip-1"]);
    // Even at a limit of one, the place goes to a document that is allowed.
    let top = ids(store
        .search_scoped("zorquat", SearchFilter::excluding(&exclude), 1)
        .unwrap());
    assert_eq!(top.len(), 1);
    assert!(!top[0].starts_with("chat/"));

    // Scope and exclusion compose; asking for both of one source is empty.
    let both = SearchFilter { scope: Some("chat/"), exclude_sources: &exclude };
    assert!(store.search_scoped("zorquat", both, 10).unwrap().is_empty());
    let scoped = SearchFilter { scope: Some("eips"), exclude_sources: &exclude };
    assert_eq!(ids(store.search_scoped("zorquat", scoped, 10).unwrap()), ["eips/eip-1"]);
}

/// A word that occurs only in a source the search never returns is absent as
/// far as that search goes. Reporting it present would silence the notice
/// for the typos and foreign vocabulary it exists to catch.
#[test]
fn a_word_found_only_in_an_excluded_source_is_reported_absent() {
    let mut store = Store::open_in_memory().unwrap();
    let mut chat = doc("chat/day-1", "one moemnt, maybe my audio");
    chat.source = "chat".to_string();
    let mut spec = doc("eips/eip-1", "the audio precompile");
    spec.source = "eips".to_string();
    store.upsert(&[chat, spec]).unwrap();
    let exclude = vec!["chat".to_string()];

    // Corpus-wide the typo exists; for a search that excludes chat it does not.
    assert!(store.unmatched_terms("moemnt", &[]).unwrap().is_empty());
    let found = store.unmatched_terms("moemnt", &exclude).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].absent_words, ["moemnt"]);
    // A word the remaining sources do hold is still found, even though its
    // first match may be in the excluded one.
    assert!(store.unmatched_terms("audio", &exclude).unwrap().is_empty());
    // And excluding a source that merely starts the same way hides nothing.
    assert!(store.unmatched_terms("moemnt", &["cha".to_string()]).unwrap().is_empty());
}
