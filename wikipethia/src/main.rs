//! CLI: sync, index, search, embed, and eval subcommands.
//!
//! There is deliberately no `add`. Sources are declared by editing
//! `sources.toml` in this repository — see the manifest header. A subcommand
//! that appended to it would be a second, worse way to do the same thing,
//! and the curation policy is a judgement call that wants a diff and a
//! review rather than a CLI flag.

mod agent_eval;
mod eval;
mod manifest;
mod publish;
mod report;

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use wikipethia_core::{Embedder, Store, WriterLock, store::EmbeddedChunk};
use wikipethia_embed::{DIM, FastEmbedder, MODEL_ID};
use wikipethia_fetch::{Adapter, HttpClient, SyncIntent, SyncState};

use manifest::{Kind, Manifest, adapter_for};
use report::{Run, Table};

#[derive(Parser)]
#[command(
    name = "wikipethia",
    version,
    // "which build am I running" is the first question when an MCP server
    // misbehaves, and the client launches the subcommand — so `wikipethia
    // mcp --version` must answer, not error.
    propagate_version = true,
    about = "A curated local corpus of Ethereum research and standards"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Fetch sources' raw material to disk, resumably.
    Sync {
        /// One source id from sources.toml; omit to sync every source.
        #[arg(long)]
        source: Option<String>,
        /// Stop after this many topics per source (already-synced count).
        #[arg(long)]
        limit: Option<usize>,
        /// Fetch this one topic instead of walking the listing. Requires
        /// --source (topic ids are source-relative). Skips if already on
        /// disk unless --force is given.
        #[arg(long)]
        topic: Option<u64>,
        /// Look at everything the source offers, not just what has changed
        /// since the last sync. Widens the search; still skips items upstream
        /// has not touched.
        #[arg(long)]
        full: bool,
        /// Refetch every item reached, whatever the local copy says. The
        /// recovery path for posts edited in place — those move no upstream
        /// timestamp, so nothing else can see them. Pair with --full to sweep
        /// a whole source; expect it to take as long as the first sync did.
        #[arg(long)]
        force: bool,
        /// Database file holding the sync checkpoints (created if missing —
        /// they have to live somewhere on a fresh clone, and the corpus is
        /// the one file that travels).
        #[arg(long, env = "WIKIPETHIA_DB", default_value = "corpus.sqlite")]
        db: PathBuf,
    },
    /// Parse raw files on disk into documents and persist to SQLite.
    Index {
        /// One source id from sources.toml; omit to index every source.
        #[arg(long)]
        source: Option<String>,
        /// Database file to write.
        #[arg(long, env = "WIKIPETHIA_DB", default_value = "corpus.sqlite")]
        db: PathBuf,
        /// Rewrite documents even when unchanged, re-cutting their chunks
        /// (and dropping their vectors). Required after a chunking change.
        #[arg(long)]
        force: bool,
    },
    /// Search the corpus (hybrid: BM25 over FTS5 fused with vector similarity).
    ///
    /// Always fused — there is no CLI switch to run one arm alone, so an A/B
    /// of the two arms here is silently fused-vs-fused. `eval` is the surface
    /// that reports them separately.
    ///
    /// Searches what the `search_posts` tool searches: every source except
    /// real-time chat. `--chat` searches what `search_chat` does instead.
    Search {
        query: String,
        /// Database file to search.
        #[arg(long, env = "WIKIPETHIA_DB", default_value = "corpus.sqlite")]
        db: PathBuf,
        /// Maximum number of documents returned.
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Search the Discord chat transcripts instead of everything else.
        #[arg(long)]
        chat: bool,
    },
    /// Compute embeddings for chunks that lack them. The first run downloads
    /// the model to the fastembed cache.
    Embed {
        /// Database file to embed.
        #[arg(long, env = "WIKIPETHIA_DB", default_value = "corpus.sqlite")]
        db: PathBuf,
        /// Discard existing vectors and re-embed everything.
        #[arg(long)]
        force: bool,
    },
    /// Build the corpus from nothing: sync, index, and embed in sequence.
    /// The clone-day command. Expect hours — the forum crawls hold to one
    /// request per second per host — and interrupt it freely; re-running
    /// resumes where it stopped.
    Build {
        /// One source id from sources.toml; omit to build everything.
        #[arg(long)]
        source: Option<String>,
        /// Database file to write.
        #[arg(long, env = "WIKIPETHIA_DB", default_value = "corpus.sqlite")]
        db: PathBuf,
    },
    /// Bring the corpus up to date: sync, index, and embed in sequence.
    /// The command to run on a schedule. Every stage is incremental, so a
    /// run with nothing new upstream does nothing and says so.
    #[command(alias = "refresh")]
    Update {
        /// One source id from sources.toml; omit to update everything.
        #[arg(long)]
        source: Option<String>,
        /// Database file to update.
        #[arg(long, env = "WIKIPETHIA_DB", default_value = "corpus.sqlite")]
        db: PathBuf,
    },
    /// Report what this corpus holds, when it was last updated, and whether
    /// it is ready to serve.
    Status {
        /// Database file to inspect.
        #[arg(long, env = "WIKIPETHIA_DB", default_value = "corpus.sqlite")]
        db: PathBuf,
    },
    /// Serve the corpus to LLM clients over MCP — stdio by default,
    /// streamable HTTP with --http. HTTP mode has NO authentication: bind
    /// loopback or a private interface; for public exposure put a
    /// rate-limiting TLS proxy in front (see deploy/), never the bare port.
    Mcp {
        /// Database file to serve.
        #[arg(long, env = "WIKIPETHIA_DB", default_value = "corpus.sqlite")]
        db: PathBuf,
        /// Serve streamable HTTP on this bind address (like 127.0.0.1:8642)
        /// instead of stdio.
        #[arg(long, value_name = "ADDR", value_parser = parse_bind_addr)]
        http: Option<SocketAddr>,
        /// Extra hostname to accept in HTTP mode on top of loopback and the
        /// bind address (e.g. a Tailscale name). Bare hostname, no port —
        /// it matches any port. Repeatable.
        #[arg(long = "allow-host", value_name = "NAME", requires = "http",
              value_parser = parse_allow_host)]
        allow_host: Vec<String>,
        /// Bind a public address anyway. The bare port has no auth and no
        /// rate limits; the sanctioned public deployment is a TLS proxy in
        /// front of a loopback bind (see deploy/). Only for the case where
        /// this host really is its own proxy.
        #[arg(long, requires = "http")]
        public_bind: bool,
    },
    /// Snapshot the corpus and publish it as a GitHub release, so adopters
    /// download in minutes what a build spends hours (and a full polite
    /// crawl) producing. Maintainer command: runs `gh` locally, no CI.
    Publish {
        /// Database file to snapshot.
        #[arg(long, env = "WIKIPETHIA_DB", default_value = "corpus.sqlite")]
        db: PathBuf,
        /// Release tag. Defaults to corpus-YYYY-MM-DD (today, UTC); a
        /// second snapshot the same day needs an explicit tag.
        #[arg(long)]
        tag: Option<String>,
        /// Directory the snapshot artifacts are written to.
        #[arg(long, default_value = "dist")]
        out: PathBuf,
        /// Do everything local — snapshot, compress, hash, release notes —
        /// print the `gh` command, and stop before running it.
        #[arg(long)]
        dry_run: bool,
    },
    /// Report near-duplicate documents across sources (e.g. a blog post
    /// cross-posted to a forum). Requires embeddings.
    Dedup {
        /// Database file to scan.
        #[arg(long, env = "WIKIPETHIA_DB", default_value = "corpus.sqlite")]
        db: PathBuf,
        /// Cosine similarity at or above which a pair is flagged.
        #[arg(long, default_value_t = 0.95)]
        threshold: f64,
        /// Anchor only on this source's documents (recommended: the newly
        /// ingested one — a full-corpus scan is one KNN query per document).
        #[arg(long)]
        source: Option<String>,
        /// Report duplicates WITHIN one source instead of across sources —
        /// the copy-paste-evolution case (execution-specs carries 24
        /// near-identical fork directories), not the cross-posting case.
        #[arg(long)]
        within_source: bool,
    },
    /// Run the retrieval eval set and report recall@10.
    Eval {
        /// Database file to search.
        #[arg(long, env = "WIKIPETHIA_DB", default_value = "corpus.sqlite")]
        db: PathBuf,
        /// Hand-written question set (see ROADMAP.md M3).
        #[arg(long, default_value = "tests/eval/questions.toml")]
        questions: PathBuf,
    },
    /// Run each eval question through headless Claude Code with wikipethia
    /// as the only tool source and grade the answer's citations.
    /// CONSUMES REAL USAGE — API credit or the authenticated Claude plan's
    /// allowance, depending on how the claude CLI is logged in; every
    /// question is a full agentic session. Use --limit for a cheap smoke
    /// run first, and --regrade to re-score existing artifacts for free.
    AgentEval {
        /// Database file the MCP server will serve.
        #[arg(long, env = "WIKIPETHIA_DB", default_value = "corpus.sqlite")]
        db: PathBuf,
        /// Question set shared with `eval`.
        #[arg(long, default_value = "tests/eval/questions.toml")]
        questions: PathBuf,
        /// Model for the headless sessions (haiku is the cheap smoke tier).
        #[arg(long, default_value = "sonnet")]
        model: String,
        /// Per-question API budget cap in USD (this build of the claude CLI
        /// has no --max-turns; the budget is the runaway bound).
        #[arg(long, default_value_t = 1.0)]
        budget_per_question: f64,
        /// Kill a question's session after this many seconds.
        #[arg(long, default_value_t = 300)]
        timeout_secs: u64,
        /// Only the first N questions (smoke runs).
        #[arg(long)]
        limit: Option<usize>,
        /// Artifacts directory; default eval-runs/<unix-epoch>/ (gitignored).
        #[arg(long)]
        out: Option<PathBuf>,
        /// Binary the session spawns (with the `mcp` subcommand) as its
        /// MCP server.
        #[arg(long, default_value = "target/release/wikipethia")]
        server_bin: PathBuf,
        /// Re-score an existing run directory's artifacts with the current
        /// grader — no sessions, no spend.
        #[arg(long)]
        regrade: Option<PathBuf>,
    },
}

/// SocketAddr's own parse error ("invalid socket address syntax") gives no
/// hint that hostnames don't qualify — and `localhost:8642` is the single
/// most likely thing a user types.
fn parse_bind_addr(s: &str) -> Result<SocketAddr, String> {
    s.parse()
        .map_err(|e| format!("needs a bind address like 127.0.0.1:8642, not a hostname: {e}"))
}

/// rmcp matches port-less allowlist entries against any port; a host:port
/// value would build an entry that matches nothing and every client would
/// 403 with no output.
fn parse_allow_host(s: &str) -> Result<String, String> {
    if s.contains(':') || s.contains('/') {
        return Err(format!(
            "takes a bare hostname (got {s:?}) — no port, no scheme; it matches any port"
        ));
    }
    Ok(s.to_string())
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Sync {
            source,
            limit,
            topic,
            full,
            force,
            db,
        } => {
            let manifest = Manifest::load()?;
            // A bare `sync` keeps the cheap checkpointed walk; `build` and
            // `update` are what widen listings routinely.
            let intent = SyncIntent {
                limit,
                full,
                full_listings: false,
                force,
                // Per source, and not known yet: `sync_sources` reads the
                // flag for each one as it reaches it.
                mirror_absent: false,
            };
            if let Some(topic_id) = topic {
                let Some(source) = source.as_deref() else {
                    bail!("--topic needs --source: topic ids are source-relative");
                };
                let entry = manifest.select(Some(source))?[0];
                // Exhaustive on purpose: every kind decides here whether
                // "--topic" means anything for it.
                let adapter = match entry.kind {
                    Kind::Discourse => manifest::discourse_adapter(entry),
                    Kind::Repo
                    | Kind::Feed
                    | Kind::Page
                    | Kind::DiscordArchive
                    | Kind::Forkcast => bail!(
                        "--topic only applies to discourse sources; {:?} is kind {:?} \
                         (every other kind refreshes wholesale — just run sync)",
                        entry.id,
                        entry.kind
                    ),
                };
                let stats = adapter.sync_topic(&mut HttpClient::new(), topic_id, force)?;
                println!(
                    "sync done: {} fetched, {} updated, {} unchanged → data/{}",
                    stats.fetched, stats.updated, stats.skipped, entry.id
                );
                return Ok(());
            }
            let table = Table::new(manifest.select(source.as_deref())?.iter().map(|s| s.id.as_str()));
            // The listing walk records checkpoints, so it needs the corpus —
            // unlike the --topic branch above, which never touches them.
            // Creation is loud: a bare sync in the wrong directory would
            // otherwise plant an empty corpus.sqlite and quietly strand its
            // checkpoints there, while the real corpus goes stale.
            if !db.exists() {
                eprintln!(
                    "note: creating {} to hold sync checkpoints — pass --db or set \
                     WIKIPETHIA_DB if your corpus lives elsewhere",
                    db.display()
                );
            }
            let store = Store::open(&db)
                .with_context(|| format!("opening {} to record checkpoints", db.display()))?;
            sync_sources(&manifest, source.as_deref(), &intent, &table, &store).into_result()
        }
        Command::Index { source, db, force } => index(source.as_deref(), &db, force),
        Command::Build { source, db } => pipeline(Run::Build, source.as_deref(), &db),
        Command::Update { source, db } => pipeline(Run::Update, source.as_deref(), &db),
        Command::Dedup {
            db,
            threshold,
            source,
            within_source,
        } => dedup(&db, threshold, source.as_deref(), within_source),
        Command::Search { query, db, limit, chat } => search(&query, &db, limit, chat),
        Command::Status { db } => status(&db),
        // In stdio mode stdout is the MCP wire: this arm must reach `run`
        // without touching any of the CLI's stdout reporting, and nothing
        // may print before dispatch. Diagnostics inside are stderr-only.
        Command::Mcp { db, http, allow_host, public_bind } => {
            wikipethia_mcp::run(db, http, allow_host, public_bind)
        }
        Command::Publish { db, tag, out, dry_run } => {
            // Existence before the lock, same reason as Embed below: the
            // lock's own open would create an empty file at a typo'd path.
            corpus_exists(&db)?;
            publish::run(&publish::Config { db, tag, out, dry_run })
        }
        Command::Embed { db, force } => {
            // Existence first: `WriterLock::acquire` opens the path with
            // `Connection::open`, which CREATES it — so taking the lock before
            // checking defeats `open_existing` and leaves an empty database
            // behind on a typo'd --db, which is exactly what open_existing
            // was added to stop. `build`/`update` are unaffected: they may
            // legitimately create the corpus.
            corpus_exists(&db)?;
            let _lock = WriterLock::acquire(&db, "embed")?;
            embed(&db, force)
        }
        Command::Eval { db, questions } => {
            let text = fs::read_to_string(&questions).with_context(|| {
                format!(
                    "reading {} — the eval set is hand-written; see ROADMAP.md M3 \
                     and tests/eval/questions.toml.example for the format",
                    questions.display()
                )
            })?;
            let questions = eval::parse_questions(&text)?;
            let store = Store::open_existing(&db)?;
            let embedder = if store.embedding_count()? > 0 {
                Some(FastEmbedder::new()?)
            } else {
                eprintln!("note: no embeddings — lexical only; run `wikipethia embed`");
                None
            };
            let f;
            let embed_query: Option<eval::EmbedQuery<'_>> = match &embedder {
                Some(e) => {
                    f = |q: &str| Ok(e.embed_query(q)?);
                    Some(&f)
                }
                None => None,
            };
            eval::run(&store, &questions, embed_query)
        }
        Command::AgentEval {
            db,
            questions,
            model,
            budget_per_question,
            timeout_secs,
            limit,
            out,
            server_bin,
            regrade,
        } => agent_eval::run(&agent_eval::Config {
            db,
            questions,
            model,
            budget_per_question,
            timeout_secs,
            limit,
            out_dir: out,
            server_bin,
            regrade,
        }),
    }
}

/// The two pipeline commands. Identical stages, because the stages are
/// already incremental — the difference between building a corpus and keeping
/// one current lives entirely in `sync`, which reads its own checkpoints. What
/// the caller picks here is what the reader is told, not what runs.
fn pipeline(run: Run, source: Option<&str>, db: &Path) -> anyhow::Result<()> {
    let manifest = Manifest::load()?;
    let selected = manifest.select(source)?;
    let table = Table::new(selected.iter().map(|s| s.id.as_str()));
    let started = std::time::Instant::now();

    println!(
        "{}: {} source{} → {}",
        run.verb(),
        selected.len(),
        report::plural(selected.len()),
        db.display()
    );
    if run == Run::Build {
        announce_build_cost(&selected);
    }
    println!();

    // `update` must not invent a corpus. `build` may — that is its job — but
    // a typo'd --db on the command meant for a timer otherwise creates an
    // empty database (WriterLock::acquire opens the path to write its meta
    // row) and then syncs, indexes and embeds the whole corpus into it:
    // hours of CPU and a full polite crawl, while the real corpus the server
    // is serving silently goes stale. Checked before the lock, because the
    // lock is what would create the file.
    if run == Run::Update {
        corpus_exists(db)?;
    }
    // Fail before the crawl, not after it. The lock proper is taken below,
    // around the two database stages; this only refuses a run that is already
    // doomed — otherwise a timer firing during a manual `embed` would spend
    // the full polite crawl (20 minutes, or hours on clone day) and only then
    // discover it cannot write.
    drop(WriterLock::acquire(db, run.verb())?);

    report::stage(1, 3, "sync");
    // Forum listings are walked to the end on every run, not just to the
    // checkpoint. A deleted post changes its topic's `posts_count` but does
    // not bump the topic in the activity listing, so a checkpointed walk
    // cannot see a removal in a quiet thread — and a removal request is
    // exactly the case that must not wait for someone to remember `--full`.
    // Costs a few minutes across both forums, nearly all of it listing
    // pages; topics upstream has not touched are still skipped without a
    // fetch. Feeds are NOT widened here: their cost is per article, not per
    // page, and a feed cannot express a deletion anyway.
    let intent = SyncIntent {
        full_listings: true,
        ..SyncIntent::default()
    };
    // The sync stage reads and records checkpoints in the corpus. Its store
    // is dropped before the lock below — checkpoint upserts don't need the
    // one-writer fence, and holding a second connection across index/embed
    // would muddy the story the lock tells.
    let store = Store::open(db).with_context(|| format!("opening {}", db.display()))?;
    let synced = sync_sources(&manifest, source, &intent, &table, &store);
    drop(store);
    // One lock across both database stages: index and embed must not
    // interleave with each other or with a hand-run stage, and releasing
    // between them would leave exactly the gap worth closing. Re-acquired
    // rather than held through the sync, so a long crawl does not lock out
    // a reader-turned-writer for its whole duration.
    let _lock = WriterLock::acquire(db, run.verb())?;
    report::stage(2, 3, "index");
    let indexed = index_with(source, db, false, Some(&table));
    report::stage(3, 3, "embed");
    let embedded = embed(db, false);

    // Report before propagating: a failed embed must not hide the fact that
    // the sync and index stages did land, or the next run's operator has no
    // idea how much of the work survived.
    let documents = indexed.as_ref().map(|i| i.written).unwrap_or(0);
    println!();
    // Both stages named, because they can disagree: a sync that
    // fetched nothing still indexes whatever an earlier bare `sync` left on
    // disk, and "0 changed, 3 written" is confusing without the labels.
    println!(
        "{} done in {} — sync: {} source{} changed; index: {} document{} written",
        run.verb(),
        report::hms(started.elapsed()),
        synced.changed.len(),
        report::plural(synced.changed.len()),
        documents,
        report::plural(documents),
    );
    synced.into_result()?;
    indexed?;
    embedded?;
    // Last, and only after every stage succeeded — still under the lock.
    let store = Store::open(db).with_context(|| format!("opening {}", db.display()))?;
    record_update(&store, source, unix_now())
        .with_context(|| format!("recording the update time in {}", db.display()))
}

/// Stamp the corpus as brought up to date at `now` — the time `status`
/// reports. Only a run over every source earns it: after `--source eips` every
/// other source is exactly as stale as it was, and a line saying "updated
/// just now" would be wrong about nearly all of the corpus.
fn record_update(store: &Store, source: Option<&str>, now: u64) -> anyhow::Result<()> {
    if source.is_none() {
        store.set_updated_at(now)?;
    }
    Ok(())
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

/// What clone day costs, said once before it starts costing it.
///
/// A full build takes as long as it takes — the polite crawl is the point.
/// So this sets the expectation and names the escape hatch rather than
/// nagging or offering to do less.
fn announce_build_cost(selected: &[&manifest::Source]) {
    let forums = selected.iter().filter(|s| s.kind == Kind::Discourse).count();
    let repos = selected.iter().filter(|s| s.kind == Kind::Repo).count();
    let feeds = selected.iter().filter(|s| s.kind == Kind::Feed).count();
    let pages = selected.iter().filter(|s| s.kind == Kind::Page).count();
    let archives = selected.iter().filter(|s| s.kind == Kind::DiscordArchive).count();
    let trackers = selected.iter().filter(|s| s.kind == Kind::Forkcast).count();
    if forums > 0 {
        println!(
            "  {forums} forum crawl{}: hours, at one request per second per host —",
            report::plural(forums)
        );
        println!("    these forums are public goods and the rate limit is deliberate.");
    }
    // Separately, not nested: `build --source vitalik` is all feeds and no
    // repos, and it still deserves to be told what it is in for.
    if repos > 0 {
        println!(
            "  {repos} repo snapshot{}: minutes.",
            report::plural(repos)
        );
    }
    if feeds > 0 {
        println!("  {feeds} feed{}: minutes.", report::plural(feeds));
    }
    if pages > 0 {
        println!("  {pages} page{}: seconds.", report::plural(pages));
    }
    if trackers > 0 {
        println!(
            "  {trackers} upgrade tracker{}: seconds.",
            report::plural(trackers)
        );
    }
    if archives > 0 {
        println!(
            "  {archives} chat archive{}: over an hour, at one request per day file.",
            report::plural(archives)
        );
    }
    println!("  Safe to interrupt at any point; re-running resumes where it stopped.");
}

/// What a multi-source sync produced: which sources changed, and which failed.
#[derive(Default)]
struct SyncOutcome {
    changed: Vec<String>,
    failed: Vec<String>,
}

impl SyncOutcome {
    fn into_result(self) -> anyhow::Result<()> {
        if !self.failed.is_empty() {
            bail!(
                "sync failed for: {} (resume by re-running)",
                self.failed.join(", ")
            );
        }
        Ok(())
    }
}

/// Sync every selected source, tolerating per-source failures — an
/// unattended multi-source sync must not let one flaky forum starve the
/// others. The caller still exits non-zero if anything failed.
///
/// Checkpoints live in `store` and pass through here by value: adapters read
/// the last one and return the advanced one, and this is the only place that
/// persists it.
fn sync_sources(
    manifest: &Manifest,
    source: Option<&str>,
    intent: &SyncIntent,
    table: &Table,
    store: &Store,
) -> SyncOutcome {
    let mut outcome = SyncOutcome::default();
    let entries = match manifest.select(source) {
        Ok(entries) => entries,
        Err(err) => {
            eprintln!("sync failed: {err:#}");
            outcome.failed.push("manifest".into());
            return outcome;
        }
    };
    for entry in entries {
        let started = std::time::Instant::now();
        let state = match load_checkpoint(store, &entry.id, &manifest::data_dir(&entry.id)) {
            Ok(state) => state,
            Err(err) => {
                eprintln!("sync {} failed: {err:#}", entry.id);
                table.row(&entry.id, "FAILED — see the error above");
                outcome.failed.push(entry.id.clone());
                continue;
            }
        };
        // A downloaded corpus carries checkpoints but not the raw mirror,
        // and the full-listings walk is only cheap when file presence can
        // answer "do I have this?" — without the files it refetches every
        // topic. Stay incremental until the mirror is rebuilt for real
        // (see `mirror_rebuilt` for what counts, per kind).
        let mirror_absent = store.mirror_absent(&entry.id).unwrap_or(false);
        let mut per_source = *intent;
        // Read by the one kind whose cost is a request per file, where "not
        // on disk" must not mean "fetch it" on a downloaded corpus.
        per_source.mirror_absent = mirror_absent;
        if mirror_absent && !intent.full && intent.full_listings {
            per_source.full_listings = false;
            if entry.kind == Kind::Discourse {
                eprintln!(
                    "sync {}: raw mirror not local (downloaded corpus) — walking \
                     incrementally; `wikipethia sync --full --source {}` rebuilds the mirror",
                    entry.id, entry.id
                );
            }
        }
        // One fresh client per source, sources strictly sequential —
        // this is what keeps "one request per second per host" true.
        match adapter_for(entry).sync(&mut HttpClient::new(), &per_source, &state) {
            Ok((stats, advanced)) => {
                let mut persist_failed = false;
                let rebuilt = mirror_rebuilt(entry.kind, &per_source, advanced.is_some());
                if let Some(next) = advanced
                    && let Err(err) = store.set_checkpoint(&entry.id, &next.to_json())
                {
                    eprintln!("sync {}: recording checkpoint failed: {err:#}", entry.id);
                    persist_failed = true;
                }
                if mirror_absent
                    && rebuilt
                    && let Err(err) = store.set_mirror_absent(&entry.id, false)
                {
                    eprintln!("sync {}: clearing the mirror flag failed: {err:#}", entry.id);
                    persist_failed = true;
                }
                if stats.changed() || stats.pruned > 0 {
                    outcome.changed.push(entry.id.clone());
                }
                if persist_failed {
                    outcome.failed.push(entry.id.clone());
                }
                table.timed_row(&entry.id, &report::describe_sync(&stats), started.elapsed());
            }
            Err(err) => {
                eprintln!("sync {} failed: {err:#}", entry.id);
                table.row(&entry.id, "FAILED — see the error above");
                outcome.failed.push(entry.id.clone());
            }
        }
    }
    outcome
}

/// Whether an Ok sync run just rebuilt the source's complete raw mirror —
/// the only event that may clear `mirror.absent`. Judged from what the walk
/// actually ran under (`opts`), not the caller's original intent.
///
/// - A repo rebuilds its mirror exactly when the tarball path ran to the
///   end, and advancing the checkpoint is that path's last act — the
///   unchanged-head shortcut returns no advance, so a partial mirror it
///   skipped over can never clear the flag.
/// - A feed can only ever re-mirror what the live feed.xml still lists, so
///   a downloader's rebuilt feed mirror is complete only if the feed
///   carries its full history — unverifiable from here, and the flag is
///   what stands between an incomplete mirror and the prune pass. Never
///   cleared; feeds cannot express removal anyway, so the skipped prune
///   costs nothing.
/// - A forum mirror is only rebuilt by an explicit `--full` walk; errors
///   propagate as Err, so Ok means every fetch landed.
/// - A page is fetched once and then never again, so most Ok syncs fetch
///   nothing. It rebuilds its mirror exactly when it did fetch, and that is
///   the only time it returns an advanced checkpoint.
/// - A Discord archive on a downloaded corpus fetches only the files that
///   changed since the checkpoint — the whole point of carrying one — so an
///   ordinary run leaves the mirror as partial as it found it. Only `--full`
///   or `--force` stop trusting the checkpoint and fetch every file that is
///   not on disk, and advancing is that walk's last act.
/// - Forkcast's mirror is three files and every sync fetches all three; an
///   error on any of them is an Err. So every Ok sync is a rebuilt mirror,
///   and it keeps no checkpoint to advance.
///
/// `--limit` caps any walk to an arbitrary slice and clears nothing.
fn mirror_rebuilt(kind: Kind, opts: &SyncIntent, advanced: bool) -> bool {
    if opts.limit.is_some() {
        return false;
    }
    match kind {
        Kind::Repo => advanced,
        Kind::Feed => false,
        Kind::Discourse => opts.full,
        Kind::Page => advanced,
        Kind::DiscordArchive => advanced && (opts.full || opts.force),
        Kind::Forkcast => true,
    }
}

/// The last known checkpoint for a source: the database row, or — once — the
/// pre-M8 `data/<id>/sync.json`, imported and then deleted. The import
/// persists before the file is removed, so an interruption between the two
/// re-imports rather than losing the checkpoint. Missing or garbled either
/// way reads as "nothing known", which costs a full walk and never skips work.
fn load_checkpoint(store: &Store, source_id: &str, data_dir: &Path) -> anyhow::Result<SyncState> {
    if let Some(json) = store.checkpoint(source_id)? {
        return Ok(SyncState::from_json(&json));
    }
    let legacy_path = data_dir.join("sync.json");
    let Ok(text) = fs::read_to_string(&legacy_path) else {
        return Ok(SyncState::default());
    };
    let state = SyncState::from_json(&text);
    if state != SyncState::default() {
        store
            .set_checkpoint(source_id, &state.to_json())
            .with_context(|| format!("importing legacy checkpoint {}", legacy_path.display()))?;
    }
    if let Err(err) = fs::remove_file(&legacy_path) {
        eprintln!(
            "warn: imported {} but could not remove it: {err} — the database copy wins from now on",
            legacy_path.display()
        );
    }
    Ok(state)
}

/// Fail before anything can create the file at `db`.
///
/// For commands that must not bring a corpus into existence but take the
/// writer lock first — the lock opens the path to write its `meta` row, so
/// `Store::open_existing` inside the command runs too late to help.
fn corpus_exists(db: &Path) -> anyhow::Result<()> {
    if !db.exists() {
        // The same error `Store::open_existing` would have raised, rather
        // than a second copy of its sentence to drift from.
        return Err(wikipethia_core::CoreError::NoCorpus(db.display().to_string()).into());
    }
    Ok(())
}

/// What this corpus holds, and whether it can actually serve a query.
///
/// The gap this closes: a half-built corpus behaved like a working one. An
/// index with no vectors still answers — hybrid search degrades silently to
/// pure BM25 — so the first sign of trouble was an answer that felt slightly
/// off, mid-conversation, with nothing to check it against.
fn status(db: &Path) -> anyhow::Result<()> {
    // On-disk size beside the path: capacity planning happens here (does
    // this fit the droplet/laptop), and a WAL that has grown large is
    // invisible everywhere else until a checkpoint absorbs it. Sampled
    // BEFORE the store opens — open re-stamps `user_version`, which itself
    // commits a WAL frame, so sampling after reports a sidecar this
    // command just created. And from the CANONICAL path: SQLite puts the
    // WAL beside the resolved file, not beside a symlink to it.
    let canonical = db.canonicalize().unwrap_or_else(|_| db.to_path_buf());
    // Absent is a real answer (a downloaded corpus has no WAL); any other
    // stat failure must not print as a confident 0 B — status gets run
    // during exactly the disk incidents that make stats fail.
    let file_len = |p: &Path| match fs::metadata(p) {
        Ok(m) => Some(m.len()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(0),
        Err(_) => None,
    };
    let size = file_len(&canonical);
    let mut wal_path = canonical.as_os_str().to_owned();
    wal_path.push("-wal");
    let wal = file_len(Path::new(&wal_path));

    let store = Store::open_existing(db).with_context(|| format!("opening {}", db.display()))?;
    let documents = store.count()?;
    let embedded = store.embedding_count()?;
    let missing = store.missing_embedding_count()?;

    let size = match (size, wal) {
        (None, _) => "size unavailable".to_string(),
        (Some(s), Some(0)) => report::bytes(s),
        (Some(s), Some(w)) => format!("{} + {} WAL", report::bytes(s), report::bytes(w)),
        (Some(s), None) => format!("{} + WAL size unavailable", report::bytes(s)),
    };
    println!("corpus     {} ({size})", canonical.display());
    // How stale the corpus is, which no count below can say. Recorded in the
    // file by the last full build/update, so a downloaded corpus reports its
    // publisher's update rather than the download. A clock behind the stamp
    // reads as "just now", not as a negative age.
    match store.updated_at()? {
        Some(at) => println!(
            "updated    {} ({})",
            report::utc_minute(at),
            report::ago(unix_now().saturating_sub(at))
        ),
        None => println!(
            "updated    not recorded — the next full `wikipethia update` records it"
        ),
    }
    // Whether the stored vectors were made by the model this build queries
    // with. `hybrid_search` drops the vector arm silently on a dimension
    // mismatch, and a same-dimension different model is worse — it returns
    // neighbours computed in another space, with no error anywhere. Comparing
    // is the whole reason this command reports the model at all.
    let model = store.embedding_model()?;
    let model_ok = model
        .as_ref()
        .is_some_and(|(m, d)| m == MODEL_ID && *d == DIM);
    match &model {
        Some((m, d)) if model_ok => println!("model      {m} ({d} dimensions)"),
        Some((m, d)) => println!("model      {m} ({d} dimensions) — MISMATCH, this build uses {MODEL_ID} ({DIM})"),
        None => println!("model      none — no embeddings yet"),
    }
    println!("documents  {documents}");
    match missing {
        0 => println!("vectors    {embedded}"),
        n => println!("vectors    {embedded} ({n} chunk{} still to embed)", report::plural(n)),
    }
    println!();

    let stats = store.source_stats()?;
    // Serving is unaffected, but updates behave differently (incremental
    // walks, no deletion pruning) — say so here rather than letting the
    // first `update`'s stderr be the only place it is ever explained.
    let unmirrored = stats
        .iter()
        .filter(|s| store.mirror_absent(&s.id).unwrap_or(false))
        .count();
    if unmirrored > 0 {
        println!(
            "mirror     not local for {unmirrored} source{} (downloaded corpus) — updates stay \
             incremental; `wikipethia sync --full --source <id>` rebuilds one",
            report::plural(unmirrored)
        );
    }
    if stats.is_empty() {
        println!("no sources — run `wikipethia build`");
    } else {
        println!("{:<16} {:>8}  tier", "source", "docs");
        for s in &stats {
            println!(
                "{:<16} {:>8}  {}",
                s.id,
                s.count,
                s.tier.as_deref().unwrap_or("-")
            );
        }
    }

    // The one line that decides whether this corpus is usable, spelled out
    // rather than left for the reader to infer from the numbers above.
    println!();
    if documents == 0 {
        println!("NOT READY: no documents. Run `wikipethia build`.");
    } else if embedded == 0 {
        println!(
            "PARTIAL: lexical search works, semantic does not. Run `wikipethia embed`."
        );
    } else if model.is_none() {
        println!(
            "PARTIAL: {embedded} vectors present but no model recorded, so semantic \
             search cannot be trusted. Re-embed with `wikipethia embed --force`."
        );
    } else if !model_ok {
        println!(
            "PARTIAL: vectors were built by a different model, so semantic search is \
             skipped and only lexical ranking runs. Re-embed with \
             `wikipethia embed --force`."
        );
    } else if missing > 0 {
        println!(
            "PARTIAL: {missing} chunk{} without a vector, so semantic search misses \
             them. Run `wikipethia embed`.",
            report::plural(missing)
        );
    } else {
        println!("READY: lexical and semantic search are both available.");
    }
    Ok(())
}

fn search(query: &str, db: &Path, limit: usize, chat: bool) -> anyhow::Result<()> {
    let store = Store::open_existing(db)?;
    if store.count()? == 0 {
        bail!("{} holds no documents — run `wikipethia build` first", db.display());
    }
    // The terminal mirrors the two search tools, so what is seen here is
    // what a client is served: chat on one side, everything else on the
    // other, never mixed.
    let stats = store.source_stats()?;
    let chat_sources = wikipethia_mcp::chat_source_ids(&stats);
    let excluded: Vec<String> = if chat {
        if chat_sources.is_empty() {
            bail!("{} holds no chat sources — nothing for --chat to search", db.display());
        }
        stats
            .iter()
            .map(|s| s.id.clone())
            .filter(|id| !chat_sources.contains(id))
            .collect()
    } else {
        chat_sources
    };
    let query_vec = query_vector(&store, query)?;
    let hits = store.hybrid_search_scoped(
        query,
        query_vec.as_deref(),
        wikipethia_core::SearchFilter::excluding(&excluded),
        limit,
    )?;
    if hits.is_empty() {
        println!("no results");
        return Ok(());
    }
    for (rank, hit) in hits.iter().enumerate() {
        let author = hit.author.as_deref().unwrap_or("unknown");
        // published is ISO-8601; the date is its first ten characters.
        let date = hit.published.get(..10).unwrap_or(&hit.published);
        let tier = hit
            .tier
            .as_deref()
            .map(|t| format!(" [{t}]"))
            .unwrap_or_default();
        println!(
            "{:2}. {:5.2}  {} — {author}, {date}{tier}",
            rank + 1,
            hit.score,
            hit.title
        );
        println!("           {}  {}", hit.doc_id, hit.url);
        println!("           {}", hit.snippet.replace('\n', " "));
    }
    Ok(())
}

/// Walk `source`'s documents (or all) and flag cross-source near-duplicate
/// pairs at or above `threshold` cosine similarity. Report-only: the gate
/// asks for flagging, not deletion — which copy is canonical is editorial.
fn dedup(
    db: &Path,
    threshold: f64,
    source: Option<&str>,
    within_source: bool,
) -> anyhow::Result<()> {
    let store = Store::open_existing(db)?;
    if store.embedding_count()? == 0 {
        bail!("{} has no embeddings — run `wikipethia embed` first", db.display());
    }
    let ids = store.doc_ids(source)?;
    if ids.is_empty() {
        bail!("no documents{}", source.map(|s| format!(" for source {s:?}")).unwrap_or_default());
    }
    let mut pairs: Vec<(f64, String, String, String)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for id in &ids {
        // Deep enough that a cross-source duplicate can't hide behind a
        // cluster of same-source near-neighbors (series parts, revisions) —
        // the same-source filter below runs AFTER this cut.
        let Some(hits) = store.similar_docs(id, 25, &[])? else {
            continue; // below the embed floor — undedupable, fine
        };
        let anchor_source = id.split('/').next().unwrap_or_default();
        for hit in hits {
            let hit_source = hit.doc_id.split('/').next().unwrap_or_default();
            let same_source = hit_source == anchor_source;
            // Cross-source duplication is the cross-posting case; within
            // one source it is copy-paste evolution (execution-specs keeps
            // 24 near-identical fork directories). Opposite questions, so
            // the caller picks one.
            if hit.score < threshold || same_source != within_source {
                continue;
            }
            let key = if *id < hit.doc_id {
                (id.clone(), hit.doc_id.clone())
            } else {
                (hit.doc_id.clone(), id.clone())
            };
            if seen.insert(key) {
                pairs.push((hit.score, id.clone(), hit.doc_id, hit.title));
            }
        }
    }
    pairs.sort_by(|a, b| b.0.total_cmp(&a.0));
    for (score, a, b, title) in &pairs {
        println!("{score:.3}  {a}  ↔  {b}  {title:?}");
    }
    println!(
        "\n{} {} pair(s) ≥ {threshold} across {} document(s)",
        pairs.len(),
        if within_source { "within-source" } else { "cross-source" },
        ids.len()
    );
    Ok(())
}

/// The query embedding, when the corpus has vectors to search against;
/// otherwise a note that ranking is lexical-only.
fn query_vector(store: &Store, query: &str) -> anyhow::Result<Option<Vec<f32>>> {
    if store.embedding_count()? == 0 {
        eprintln!("note: no embeddings — BM25 only; run `wikipethia embed` for hybrid search");
        return Ok(None);
    }
    let missing = store.missing_embedding_count()?;
    if missing > 0 {
        eprintln!("note: {missing} chunks lack embeddings — run `wikipethia embed`");
    }
    Ok(Some(FastEmbedder::new()?.embed_query(query)?))
}

fn embed(db: &Path, force: bool) -> anyhow::Result<()> {
    let mut store = Store::open_existing(db)?;
    if store.count()? == 0 {
        bail!("{} holds no documents — run `wikipethia build` first", db.display());
    }
    let embedder = FastEmbedder::new()?;
    if store.ensure_embedding_space(MODEL_ID, DIM, force)? {
        println!("existing vectors discarded — re-embedding everything");
    }
    let total = store.missing_embedding_count()?;
    if total == 0 {
        println!(
            "nothing to do: {} vectors present, model {MODEL_ID}",
            store.embedding_count()?
        );
        return Ok(());
    }
    let mut done = 0usize;
    let mut stalled = 0usize;
    let started = std::time::Instant::now();
    let mut last_note = std::time::Instant::now();
    loop {
        let batch = store.chunks_missing_embedding(64)?;
        if batch.is_empty() {
            break;
        }
        let texts: Vec<String> = batch
            .iter()
            .map(|c| c.content.clone())
            .collect();
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        let vectors = embedder.embed(&refs)?;
        let rows: Vec<EmbeddedChunk<'_>> = batch
            .iter()
            .zip(vectors)
            .map(|(c, vector)| EmbeddedChunk {
                rowid: c.rowid,
                content: &c.content,
                vector,
            })
            .collect();
        // Vectors whose chunk changed underneath them are dropped rather than
        // written against text they do not describe. Those chunks still read
        // as missing, so the next batch re-reads and re-embeds them — but a
        // batch that lands nothing at all twice running is not self-healing,
        // it is a loop, so say what it means and stop.
        let written = store.write_embeddings(&rows)?;
        if written < rows.len() {
            eprintln!(
                "note: {} of {} vectors dropped — their chunks changed mid-embed; \
                 re-reading them next batch",
                rows.len() - written,
                rows.len()
            );
        }
        if written == 0 {
            stalled += 1;
            if stalled >= 2 {
                bail!(
                    "embed made no progress across two batches of {} chunks — every \
                     vector was rejected because its chunk changed while being \
                     embedded. Something else is writing to {} concurrently; stop it \
                     and re-run.",
                    rows.len(),
                    db.display()
                );
            }
            continue;
        }
        stalled = 0;
        done += written;
        // Rate and ETA, throttled: a full embed runs long enough that
        // "how much longer" is the question, not "is it moving".
        if last_note.elapsed().as_secs() >= 5 || done == total {
            let rate = done as f64 / started.elapsed().as_secs_f64().max(0.001);
            let left = (total - done) as f64 / rate.max(0.001);
            println!(
                "embedded {done}/{total} ({rate:.0}/s, ~{}m{:02}s left)",
                (left as u64) / 60,
                (left as u64) % 60
            );
            last_note = std::time::Instant::now();
        }
    }
    println!(
        "embed done: {done} chunks, model {MODEL_ID} → {}",
        db.display()
    );
    Ok(())
}

/// The standalone `index` command: same pass, its own summary line, and its
/// own lock — `build`/`update` hold one across both database stages instead.
fn index(source: Option<&str>, db: &Path, force: bool) -> anyhow::Result<()> {
    let _lock = WriterLock::acquire(db, "index")?;
    index_with(source, db, force, None).map(|_| ())
}

/// `table` is `Some` when running inside `build`/`update`, which wants one
/// aligned row per source instead of a standalone summary.
fn index_with(
    source: Option<&str>,
    db: &Path,
    force: bool,
    table: Option<&Table>,
) -> anyhow::Result<IndexOutcome> {
    let manifest = Manifest::load()?;
    let selected = manifest.select(source)?;
    let mut store = Store::open(db)?;
    // Record every manifest source's url/tier, not just the selected ones —
    // a filtered index run must still keep tiers fresh.
    for entry in &manifest.sources {
        store.upsert_source(&entry.id, entry.public_url(), &entry.tier)?;
    }

    let mut total = IndexOutcome::default();
    for entry in selected {
        let mut counts = IndexOutcome::default();
        let adapter = adapter_for(entry);
        let paths = match adapter.raw_files() {
            Ok(paths) => paths,
            // An explicitly requested source with nothing on disk is an
            // error — succeeding with "0 files" would let a scripted
            // sync-then-index pipeline pass against an empty corpus. Only
            // an index-everything run skips quietly past unsynced sources.
            Err(err) if source.is_some() => {
                return Err(err).context(format!("reading {}'s raw files — run sync first?", entry.id));
            }
            Err(err) => {
                eprintln!("skipping {}: {err} — run sync first?", entry.id);
                continue;
            }
        };
        // Parsing tens of thousands of files takes minutes; without a
        // heartbeat the whole source is one silent gap.
        eprintln!("index {}: {} raw files…", entry.id, paths.len());
        let started = std::time::Instant::now();
        let mut last_note = std::time::Instant::now();
        let mut seen_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        for (done, path) in paths.iter().enumerate() {
            if last_note.elapsed().as_secs() >= 5 {
                eprintln!("index {}: {done}/{} files…", entry.id, paths.len());
                last_note = std::time::Instant::now();
            }
            // One bad file shouldn't sink the run; report it and keep going.
            match index_raw_file(&mut store, adapter.as_ref(), path, force, &mut seen_ids) {
                Ok((wrote, parsed)) => {
                    counts.files += 1;
                    counts.written += wrote;
                    counts.unchanged += parsed - wrote;
                }
                Err(err) => {
                    counts.errors += 1;
                    eprintln!("error {}: {err:#}", path.display());
                }
            }
        }
        eprintln!(
            "index {}: done in {} ({} errors)",
            entry.id,
            report::hms(started.elapsed()),
            counts.errors
        );
        // Prune index entries whose raw files disappeared (upstream
        // deletions/renames — sync already pruned the raw files). Only when
        // this source parsed cleanly: a failed file's documents are absent
        // from seen_ids and must not read as deletions. And never on a
        // downloaded corpus, whose documents have no raw files at all —
        // pruning there would read the entire source as deleted.
        if store.mirror_absent(&entry.id)? {
            eprintln!(
                "index {}: raw mirror not local (downloaded corpus) — skipping the deletion \
                 pass; `wikipethia sync --full --source {}` rebuilds the mirror",
                entry.id, entry.id
            );
        } else if !adapter.mirror_complete() {
            // An interrupted or `--limit`ed sync leaves a slice of the
            // source on disk. What is there has been indexed above; what is
            // not there is not evidence of anything.
            eprintln!(
                "index {}: the raw mirror is incomplete (a sync has not run to its end) — \
                 skipping the deletion pass; `wikipethia sync --source {}` finishes it",
                entry.id, entry.id
            );
        } else if counts.errors == 0 {
            for id in store.doc_ids(Some(&entry.id))? {
                if !seen_ids.contains(&id) {
                    store.delete_document(&id)?;
                    counts.pruned += 1;
                    eprintln!("unindex {id} (raw file gone)");
                }
            }
        }
        if let Some(table) = table {
            table.row(&entry.id, &counts.describe());
        }
        total.add(&counts);
    }
    // The standalone command still prints its own one-line summary; inside a
    // pipeline the per-source rows above have already said it, and the run
    // summary says the rest.
    if table.is_none() {
        println!(
            "index done: {} files, {} documents written, {} unchanged, {} unindexed, \
             {} errors → {}",
            total.files,
            total.written,
            total.unchanged,
            total.pruned,
            total.errors,
            db.display()
        );
    }
    if total.errors > 0 {
        bail!("{} raw file(s) failed to index", total.errors);
    }
    // Only worth saying to someone who ran `index` on its own. Inside a
    // pipeline the very next stage embeds them, and advising otherwise reads
    // as a warning about work already in hand.
    if table.is_none() {
        let missing = store.missing_embedding_count()?;
        if missing > 0 {
            println!(
                "{missing} chunks lack embeddings — run `wikipethia embed` to enable hybrid search"
            );
        }
    }
    Ok(total)
}

/// What one index pass wrote, per source and in total.
#[derive(Default)]
struct IndexOutcome {
    files: usize,
    written: usize,
    unchanged: usize,
    pruned: usize,
    errors: usize,
}

impl IndexOutcome {
    fn add(&mut self, other: &IndexOutcome) {
        self.files += other.files;
        self.written += other.written;
        self.unchanged += other.unchanged;
        self.pruned += other.pruned;
        self.errors += other.errors;
    }

    /// Same rule as the sync rows: say what changed, and say "up to date"
    /// rather than reciting zeroes when nothing did.
    fn describe(&self) -> String {
        let mut parts = Vec::new();
        if self.written > 0 {
            parts.push(format!(
                "{} document{} written",
                self.written,
                report::plural(self.written)
            ));
        }
        if self.pruned > 0 {
            parts.push(format!(
                "{} unindexed",
                self.pruned
            ));
        }
        if self.errors > 0 {
            parts.push(format!(
                "{} error{}",
                self.errors,
                report::plural(self.errors)
            ));
        }
        if parts.is_empty() {
            parts.push("up to date".into());
        } else if self.unchanged > 0 {
            parts.push(format!("{} unchanged", self.unchanged));
        }
        parts.join(", ")
    }
}

/// Returns (written, parsed) so the caller can report unchanged counts;
/// records every parsed doc id in `seen_ids` for the stale-doc prune.
fn index_raw_file(
    store: &mut Store,
    adapter: &dyn Adapter,
    path: &Path,
    force: bool,
    seen_ids: &mut std::collections::HashSet<String>,
) -> anyhow::Result<(usize, usize)> {
    let docs = adapter.parse_file(path)?;
    seen_ids.extend(docs.iter().map(|d| d.id.clone()));
    let written = if force {
        store.upsert_forced(&docs)?
    } else {
        store.upsert(&docs)?
    };
    Ok((written, docs.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(watermark: &str) -> SyncState {
        SyncState {
            bumped_watermark: watermark.into(),
            ..SyncState::default()
        }
    }

    #[test]
    fn a_legacy_sync_json_is_imported_once_and_deleted() {
        let store = Store::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("sync.json");
        fs::write(&legacy, state("2026-01-01T00:00:00.000Z").to_json()).unwrap();

        let loaded = load_checkpoint(&store, "testforum", dir.path()).unwrap();
        assert_eq!(loaded, state("2026-01-01T00:00:00.000Z"));
        assert!(!legacy.exists(), "the imported file must not linger as a second truth");
        assert_eq!(
            store.checkpoint("testforum").unwrap(),
            Some(state("2026-01-01T00:00:00.000Z").to_json())
        );
    }

    #[test]
    fn the_database_stays_canonical_over_a_reappearing_legacy_file() {
        let store = Store::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        store
            .set_checkpoint("testforum", &state("2026-02-02T00:00:00.000Z").to_json())
            .unwrap();
        // A restored backup drops an old sync.json back in place; it must
        // neither be believed nor deleted — it was never imported.
        let legacy = dir.path().join("sync.json");
        fs::write(&legacy, state("2020-01-01T00:00:00.000Z").to_json()).unwrap();

        let loaded = load_checkpoint(&store, "testforum", dir.path()).unwrap();
        assert_eq!(loaded, state("2026-02-02T00:00:00.000Z"));
        assert!(legacy.exists());
    }

    #[test]
    fn no_checkpoint_anywhere_reads_as_nothing_known() {
        let store = Store::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let loaded = load_checkpoint(&store, "testforum", dir.path()).unwrap();
        assert_eq!(loaded, SyncState::default());
        // A default state is not worth a row.
        assert_eq!(store.checkpoint("testforum").unwrap(), None);
    }

    #[test]
    fn only_a_run_over_every_source_records_the_update_time() {
        let store = Store::open_in_memory().unwrap();
        // One source refreshed says nothing about the rest of the corpus.
        record_update(&store, Some("eips"), 1_787_616_000).unwrap();
        assert_eq!(store.updated_at().unwrap(), None);

        record_update(&store, None, 1_787_616_000).unwrap();
        assert_eq!(store.updated_at().unwrap(), Some(1_787_616_000));

        // A later filtered run leaves the last full update's time standing.
        record_update(&store, Some("eips"), 1_796_142_690).unwrap();
        assert_eq!(store.updated_at().unwrap(), Some(1_787_616_000));
    }

    #[test]
    fn mirror_rebuilt_requires_real_evidence_per_kind() {
        let plain = SyncIntent::default();
        let full = SyncIntent { full: true, ..SyncIntent::default() };
        let limited = SyncIntent { limit: Some(5), full: true, ..SyncIntent::default() };

        // Repo: only a run that advanced the checkpoint unpacked a tarball —
        // the unchanged-head shortcut over a partial mirror advances nothing
        // and must not clear the flag.
        assert!(mirror_rebuilt(Kind::Repo, &plain, true));
        assert!(!mirror_rebuilt(Kind::Repo, &plain, false));

        // Feed: a rebuild can only re-mirror what the live feed still
        // lists, so it is never evidence of a complete mirror.
        assert!(!mirror_rebuilt(Kind::Feed, &plain, false));
        assert!(!mirror_rebuilt(Kind::Feed, &full, false));

        // Discourse: an explicit --full walk, and nothing less.
        assert!(mirror_rebuilt(Kind::Discourse, &full, true));
        assert!(mirror_rebuilt(Kind::Discourse, &full, false));
        assert!(!mirror_rebuilt(Kind::Discourse, &plain, true));

        // Page: fetched once. The sync that fetched it advances the
        // checkpoint; every later one makes no request and rebuilds nothing —
        // which is every sync a downloaded corpus ever runs.
        assert!(mirror_rebuilt(Kind::Page, &plain, true));
        assert!(!mirror_rebuilt(Kind::Page, &plain, false));

        // An archive's ordinary run on a downloaded corpus fetches only what
        // changed, so advancing proves nothing about the mirror.
        assert!(!mirror_rebuilt(Kind::DiscordArchive, &plain, true));
        assert!(mirror_rebuilt(Kind::DiscordArchive, &full, true));
        assert!(!mirror_rebuilt(Kind::DiscordArchive, &full, false));
        let forced = SyncIntent { force: true, ..SyncIntent::default() };
        assert!(mirror_rebuilt(Kind::DiscordArchive, &forced, true));

        // Forkcast: three files, every one fetched by any sync that returns
        // Ok. It keeps no checkpoint, so nothing ever "advances".
        assert!(mirror_rebuilt(Kind::Forkcast, &plain, false));

        // --limit caps any walk to an arbitrary slice.
        assert!(!mirror_rebuilt(Kind::Discourse, &limited, true));
        assert!(!mirror_rebuilt(Kind::Repo, &limited, true));
        assert!(!mirror_rebuilt(Kind::Forkcast, &limited, false));
    }

    #[test]
    fn a_garbled_legacy_file_imports_nothing_but_is_still_removed() {
        let store = Store::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("sync.json");
        fs::write(&legacy, "{ truncated").unwrap();

        let loaded = load_checkpoint(&store, "testforum", dir.path()).unwrap();
        assert_eq!(loaded, SyncState::default());
        assert_eq!(store.checkpoint("testforum").unwrap(), None);
        assert!(!legacy.exists(), "garbage is not a checkpoint and must not stay one");
    }
}
