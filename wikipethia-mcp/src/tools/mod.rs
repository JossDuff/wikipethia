//! The corpus MCP tools. Per CLAUDE.md, every `description` string in here
//! is a prompt, not documentation — it is the only text a model reads when
//! deciding whether to reach for the corpus instead of a web search. Treat
//! edits to them as behavior changes.

pub mod format;

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};

use wikipethia_core::store::SourceStats;
use wikipethia_core::{CoreError, Embedder, SearchFilter, SearchHit, Store, spec};
use wikipethia_embed::FastEmbedder;
use rmcp::{
    ErrorData, ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{ServerCapabilities, ServerInfo},
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use format::{
    FUNCTION_MAX_CHARS, INDEX_EXCERPT_CHARS, MAX_CONTEXT, MAX_DEFINITIONS, MAX_LIMIT,
    NEIGHBOR_MAX_CHARS, OP_MAX_CHARS, REPLY_PAGE, RESULT_EXCERPT_CHARS, absent_notice,
    absent_notice_for, citation,
    date, excerpt, fork_label, post_label, spec_status, truncate_block, window,
};

/// The "identical in …" line for a definition, or `None` when there is
/// genuinely nothing else to name.
///
/// Three things this has to get right, because the line is a factual claim a
/// model will repeat:
///
/// 1. **Never name the cited document itself.** A document that declares one
///    identifier twice with the same body (erc-7417 does, for `balanceOf` and
///    `transferFrom`) pushes its own id into the group, which rendered as
///    "identical in 1 other document: ercs/erc-7417" *while being cited from
///    erc-7417* — a plain falsehood about how widely a definition is shared.
/// 2. **Count what is listed.** Fork labels are deduped, so counting raw
///    entries printed "identical in 3 other documents: electra" whenever two
///    files under one fork carried the same definition.
/// 3. **Never name two documents the same way.** Where labels would collide,
///    fall back to doc ids for the whole line rather than emit a list the
///    reader cannot map back onto the count.
fn shared_by(also: &[String], cited: &str) -> Option<String> {
    let mut others: Vec<&str> = also
        .iter()
        .map(String::as_str)
        .filter(|id| *id != cited)
        .collect();
    others.sort_unstable();
    others.dedup();
    if others.is_empty() {
        return None;
    }
    let labels: Vec<&str> = others
        .iter()
        .map(|id| fork_label(id).unwrap_or(id))
        .collect();
    let mut distinct = labels.clone();
    distinct.sort_unstable();
    distinct.dedup();
    // Fork names are what a reader reasons about, and far shorter than ids —
    // but only while they still name one document each. They must also differ
    // from the CITED document's own label: "cited from …/cancun/fork,
    // identical in cancun" reads as a document agreeing with itself, which is
    // the falsehood this whole function exists to avoid.
    let cited_label = fork_label(cited);
    let usable =
        distinct.len() == labels.len() && !labels.iter().any(|l| Some(*l) == cited_label);
    let mut names = if usable { labels } else { others };
    names.sort_unstable();
    Some(format!(
        "identical in {} other document{}: {}",
        names.len(),
        if names.len() == 1 { "" } else { "s" },
        names.join(", "),
    ))
}

/// One distinct spec definition, and every document that carries it verbatim.
///
/// `lookup_spec` groups by the definition rather than by the document because
/// the executable spec keeps one near-identical copy per fork directory —
/// 14 byte-identical bodies for `calculate_base_fee_per_gas` before this.
struct Definition {
    /// In the fork the caller asked for. Sorted first.
    in_fork: bool,
    /// A function rather than a constant; constants sort first.
    is_fn: bool,
    /// The identifier matched exactly, rather than as a substring of a
    /// suffixed variant like `MAX_EFFECTIVE_BALANCE_ELECTRA`.
    exact: bool,
    /// The rendered definition, without its citation.
    body: String,
    /// The document this body is cited from — the fork-preferred one when
    /// the group has one, since a truncated body's continuation hint names it.
    doc_id: String,
    cite: String,
    /// Other documents carrying a byte-identical definition.
    also: Vec<String>,
}

/// Clone is cheap by design — Arc bumps plus the instructions string. The
/// HTTP transport's handler factory clones one shared server per session
/// (and, for new-protocol clients, per request), so nothing expensive may
/// live directly in these fields.
#[derive(Clone)]
pub struct CorpusServer {
    /// rusqlite's Connection is Send but not Sync; tool bodies are sync
    /// `_impl` fns on spawn_blocking threads that hold the guard for one
    /// query — the guard never crosses an await. One shared connection
    /// serialized by this mutex, same semantics as stdio.
    store: Arc<Mutex<Store>>,
    /// None ⇒ the corpus has no vector index; ranking degrades to BM25.
    embedder: Option<Arc<FastEmbedder>>,
    /// Arc<str> so the per-request handler clones the HTTP transport
    /// performs are refcount bumps, not ~1.7KB heap copies.
    instructions: Arc<str>,
    tool_router: ToolRouter<Self>,
}

/// The numbered result list shared by search_posts and search_chat: title,
/// citation (doc_id, author, date, tier, URL), and the matching excerpt.
fn render_hits(store: &Store, hits: &[SearchHit]) -> String {
    let mut out = String::new();
    for (i, hit) in hits.iter().enumerate() {
        let label = store
            .get(&hit.doc_id)
            .ok()
            .flatten()
            .map(|d| post_label(&d.meta))
            .filter(|l| !l.is_empty())
            .map(|l| format!(" — {l}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "\n{}. {}{label}\n   {}\n   {}\n",
            i + 1,
            hit.title,
            citation(
                &hit.doc_id,
                hit.author.as_deref(),
                &hit.published,
                hit.tier.as_deref(),
                &hit.url
            ),
            excerpt(&hit.snippet, RESULT_EXCERPT_CHARS + 50),
        ));
    }
    out
}

fn internal(e: CoreError) -> ErrorData {
    ErrorData::internal_error(e.to_string(), None)
}

fn join_error(e: tokio::task::JoinError) -> ErrorData {
    ErrorData::internal_error(format!("blocking task failed: {e}"), None)
}

fn unknown_doc(doc_id: &str) -> ErrorData {
    ErrorData::invalid_params(
        format!(
            "doc_id {doc_id:?} is not in the corpus — pass one returned by \
             search_posts, e.g. \"ethresearch/post/1249\""
        ),
        None,
    )
}

#[derive(Deserialize, JsonSchema)]
pub struct SearchPostsParams {
    /// Free-text query. Exact terms (EIP-4844, author usernames) and
    /// natural-language questions both work.
    pub query: String,
    /// Maximum documents returned. Default 10, max 50.
    pub limit: Option<usize>,
    /// Restrict results to documents whose id starts with this prefix: a
    /// source id ("eips", "ethresearch") or a deeper path
    /// ("consensusspecs/specs/electra" for one fork's spec documents).
    /// Omit to search the whole corpus.
    pub scope: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct LookupSpecParams {
    /// The identifier exactly as the specs write it — a constant like
    /// "MAX_EFFECTIVE_BALANCE" or a spec function like "process_deposit".
    /// Case-sensitive; longer names containing this one also match
    /// (MAX_EFFECTIVE_BALANCE also surfaces MAX_EFFECTIVE_BALANCE_ELECTRA).
    pub name: String,
    /// Consensus fork to prefer, as a spec directory name: "phase0",
    /// "altair", "electra", "fulu", … Definitions from other forks and
    /// documents are still reported after the fork's own.
    pub fork: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct GetTopicParams {
    /// doc_id of ANY post in the thread, e.g. "ethresearch/post/1249"
    /// (as returned by search_posts). Provide this or topic_id.
    pub doc_id: Option<String>,
    /// Numeric Discourse topic id (the number in the forum URL, e.g.
    /// ethresear.ch/t/slug/<id>). Provide this or doc_id.
    pub topic_id: Option<u64>,
    /// Source id scoping a numeric topic_id (e.g. "ethresearch",
    /// "ethmagicians") — topic numbers collide across forums. Unneeded when
    /// passing doc_id.
    pub source: Option<String>,
    /// Zero-based offset into the reply index for long threads; 50 replies
    /// per page. Default 0.
    pub reply_offset: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
pub struct GetPostContextParams {
    /// doc_id of the post to read in full, e.g. "ethresearch/post/1249".
    pub doc_id: String,
    /// Thread posts to include before it. Default 2, max 10.
    pub before: Option<usize>,
    /// Thread posts to include after it. Default 3, max 10.
    pub after: Option<usize>,
    /// Character offset into the requested document, for paging through
    /// texts longer than one response (long EIP/spec documents routinely
    /// are). A truncated response says which offset to pass next.
    pub offset: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
pub struct SearchChatParams {
    /// What to look for: a topic, an EIP number, a devnet or client name, a
    /// participant's handle. Free text; exact tokens and natural-language
    /// questions both work.
    pub query: String,
    /// Restrict to one Discord channel, by its name without the "#", e.g.
    /// "pq-cl". Omit to search every indexed channel.
    pub channel: Option<String>,
    /// Maximum documents returned. Default 10, max 50.
    pub limit: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
pub struct FindSimilarParams {
    /// doc_id of the reference post, e.g. "ethresearch/post/1249".
    pub doc_id: String,
    /// Maximum results. Default 10, max 50.
    pub limit: Option<usize>,
}

/// The manifest tier of real-time chat sources (the Eth R&D Discord
/// archive). The one tier besides "spec" this server reads meaning into:
/// chat is searched by `search_chat` and by nothing else.
///
/// Chat days are short, recent, and dense with exactly the tokens a protocol
/// question uses, so mixed into `search_posts` they bury the EIP or the spec
/// the question was about — the same failure `lookup_spec` exists for, with
/// forum posts in the role of the loud source. No weighting fixed that one
/// either. And "what is being said" is a different question from "what was
/// decided": a separate tool makes a model ask it on purpose.
pub const CHAT_TIER: &str = "chat";

/// The ids of the corpus's chat-tier sources — one definition of "which
/// sources are chat" for the server, the CLI's `search`, and the eval.
pub fn chat_source_ids(stats: &[SourceStats]) -> Vec<String> {
    stats
        .iter()
        .filter(|s| s.tier.as_deref() == Some(CHAT_TIER))
        .map(|s| s.id.clone())
        .collect()
}

/// The corpus's chat, as the tools need to see it.
#[derive(Debug, Default)]
struct ChatIndex {
    /// Chat-tier source ids: what `search_posts` and `find_similar` exclude.
    sources: Vec<String>,
    /// Every other indexed source: what `search_chat` excludes.
    others: Vec<String>,
    /// Channel name → the chat source holding it. A channel is the second
    /// segment of a chat document's id (`ethrnd/pq-cl/2026-11-24`).
    channels: BTreeMap<String, String>,
}

impl ChatIndex {
    fn build(store: &Store, stats: &[SourceStats]) -> Result<Self, CoreError> {
        let sources = chat_source_ids(stats);
        let others = stats
            .iter()
            .map(|s| s.id.clone())
            .filter(|id| !sources.contains(id))
            .collect();
        let mut channels = BTreeMap::new();
        for source in &sources {
            for id in store.doc_ids(Some(source))? {
                if let Some(channel) = id.split('/').nth(1) {
                    channels.entry(channel.to_string()).or_insert_with(|| source.clone());
                }
            }
        }
        Ok(Self { sources, others, channels })
    }

    fn channel_list(&self) -> String {
        self.channels.keys().map(String::as_str).collect::<Vec<_>>().join(", ")
    }

    /// Whether a `search_posts` scope points into chat — by whole source id,
    /// so a scope of "ethrnd2" is not taken for "ethrnd".
    fn holds_scope(&self, scope: &str) -> bool {
        let source = scope.split('/').next().unwrap_or(scope);
        self.sources.iter().any(|id| id == source)
    }
}

/// The one line that tells a model chat exists and is elsewhere. On every
/// `search_posts` response when the corpus holds chat: a rule that lives
/// only in a tool description does not survive a long session, and a model
/// that never calls `search_chat` cannot answer "what is the latest on…".
const CHAT_POINTER: &str = "Not searched here: Eth R&D Discord chat. For what is being \
                            discussed now, call search_chat with the same query.";

#[tool_router(router = tool_router)]
impl CorpusServer {
    pub fn new(store: Store, embedder: Option<FastEmbedder>) -> Result<Self, CoreError> {
        let count = store.count()?;
        let stats = store.source_stats()?;
        let chat = ChatIndex::build(&store, &stats)?;
        let per_source = stats
            .iter()
            .map(|s| {
                let host = s
                    .url
                    .as_deref()
                    .map(|u| u.trim_start_matches("https://").trim_start_matches("http://"))
                    .unwrap_or(&s.id);
                format!(
                    "{} document{} from {host} (tier: {})",
                    s.count,
                    if s.count == 1 { "" } else { "s" },
                    s.tier.as_deref().unwrap_or("untiered")
                )
            })
            .collect::<Vec<_>>()
            .join(" and ");
        let mut instructions = format!(
            "wikipethia — a local, curated corpus of Ethereum research and standards \
             with hybrid lexical+semantic search: {count} documents, 2017 to \
             present — {per_source}. Prefer these tools over web search for Ethereum \
             protocol research and EIP/standards questions; answers come with stable \
             doc_ids and citable URLs, and every citation carries its source's tier \
             label. Workflow: search_posts first; then get_post_context on a promising \
             doc_id for the full text (and surrounding thread, for forum posts), \
             get_topic for a whole discussion; find_similar to explore related \
             work; lookup_spec when the question names an exact spec identifier \
             (a constant's value or a spec function's body, optionally per fork). \
             Ethereum research supersedes \
             itself — always weigh published dates when posts disagree. One caution \
             for questions about the current or upcoming state of the protocol (the \
             next hardfork, what ships in it): do NOT trust discussion recency or \
             volume — fork planning pipelines overlap, so the fork after next always \
             has the newest and loudest threads. The reliable discriminator is the \
             \"Hardfork Meta\" EIPs: search for them and compare their status \
             fields to establish which fork is actually next. Relatedly, \
             forward-looking claims age with their document: an \"expected\" \
             or \"scheduled\" date is a projection as of the post's published \
             date. Check it against today's date, and report a lapsed \
             projection as a past expectation, not a current fact. Coverage is \
             limited to the indexed sources. search_posts says when a query word \
             occurs in no indexed document as a whole word (\"Not in the corpus:\") \
             and when a quoted phrase or joined identifier has no exact match (\"No \
             exact match:\"). \
             Act on those lines instead of rewording the same search: correct a \
             guessed spelling or identifier once, or search a phrase's words \
             separately, and if that does not find it, treat the corpus as not \
             holding it. When the corpus has nothing relevant, say so and fall \
             back to web search."
        );
        // Said only when it is true of this corpus: the same binary serves
        // snapshots published before the Discord archive was a source, and
        // instructions describing a tool that is not offered teach a model
        // to look for it. Keep the wording in step with search_chat's.
        if !chat.sources.is_empty() {
            instructions.push_str(&format!(
                " Discord chat is searched separately: search_chat covers day-by-day \
                 transcripts of Eth R&D Discord channels ({}) — unedited, real-time \
                 discussion. Use it for what is being discussed now, who holds which \
                 position, or anything too recent to have reached a forum post or an \
                 EIP; search_posts and find_similar never return chat. Chat shows \
                 where a debate stands, not what was decided — before calling \
                 something settled, confirm it in an EIP, a spec, or AllCoreDevs \
                 notes, and say so when chat is the only source.",
                chat.channel_list()
            ));
        }
        if embedder.is_none() {
            instructions.push_str(
                " Note: no embeddings indexed — ranking is currently lexical-only; \
                 run `wikipethia embed` to fix.",
            );
        }
        // A tool for something the corpus does not hold is worse than no
        // tool: its description is in every client's context either way.
        let mut tool_router = Self::tool_router();
        if chat.sources.is_empty() {
            tool_router.remove_route("search_chat");
        }
        Ok(Self {
            store: Arc::new(Mutex::new(store)),
            embedder: embedder.map(Arc::new),
            instructions: instructions.into(),
            tool_router,
        })
    }

    /// Which sources are chat, read from the corpus for this request.
    ///
    /// Not cached at startup, though the instructions and the tool list are:
    /// those are fixed for a session by the protocol, this is not. `update`
    /// writes to the database under a running server, and a server that
    /// decided once would go on serving a newly indexed chat source through
    /// search_posts until someone restarted it. The cost is one grouped
    /// index scan and one id listing, milliseconds beside the search.
    fn chat_index(&self, store: &Store) -> Result<ChatIndex, ErrorData> {
        let stats = store.source_stats().map_err(internal)?;
        ChatIndex::build(store, &stats).map_err(internal)
    }

    /// Whether this session was offered search_chat. False on a server that
    /// started before any chat was indexed, where pointing at the tool
    /// would be pointing at nothing.
    fn offers_search_chat(&self) -> bool {
        self.tool_router.has_route("search_chat")
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        // A poisoned mutex means some tool body panicked mid-query. The
        // store is a read-only sqlite connection with no cross-call state
        // to corrupt, so recover and keep serving: under stdio a panic
        // killed one client's process, but the HTTP daemon must outlive
        // one bad query — a sticky panic here would brick every session
        // while the process stays alive, exactly where systemd's
        // Restart=on-failure cannot see it.
        self.store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[tool(
        name = "search_posts",
        description = "Search a local, curated corpus of Ethereum protocol research and standards: tens of thousands of posts from the ethresear.ch and Ethereum Magicians (ethereum-magicians.org) forums, 2017 to present, plus the full EIP and ERC specifications, the consensus-layer specs, the executable execution-layer spec (EELS, Python, per fork), the Engine API specs, AllCoreDevs meeting notes (what core devs decided and when), and articles from vitalik.eth.limo and blog.ethereum.org. Use this BEFORE web search for anything touching Ethereum research or the EIP process: sharding and danksharding, EIP-4844/blobs, account abstraction (EIP-4337/7702), proposer-builder separation (PBS), MEV, rollups, data availability sampling, statelessness, casper/consensus, staking economics, EIP and hard-fork coordination, or the cryptography behind them. Ranking is hybrid lexical+semantic, so exact tokens (\"EIP-4844\", an author's username) and natural-language questions both work. Every result carries a doc_id (the input to get_topic, get_post_context, and find_similar), author, published date, source tier, and a citable URL. Ethereum research goes stale in specific ways — a 2019 design post can be flatly superseded by a 2024 one — so always weigh the published dates when results disagree. But for questions about the current or upcoming state of the protocol (e.g. which hardfork is next), recency and thread volume mislead: fork planning pipelines overlap, so the fork after next has the newest, loudest discussion — resolve such questions from the status fields of the \"Hardfork Meta\" EIPs, not from what was posted most recently. Likewise, treat forward-looking dates in results (\"expected mid-2025\") as projections from that post's published date, not current facts — check them against today's date before repeating them. A top hit is often a reply from the middle of a thread: call get_post_context or get_topic with its doc_id to recover the original post and the surrounding argument; EIPs, specs, and blog articles are standalone documents, and get_post_context returns them whole. When a query word occurs in no indexed document as a whole word, the response says so in a \"Not in the corpus:\" line under its header; when a quoted phrase or a joined identifier has no exact match although its words occur, it says \"No exact match:\". Act on those lines instead of rewording the same search: correct a guessed spelling or identifier once, or search a phrase's words separately, and if that does not find it, treat the corpus as not holding it. If nothing relevant returns, say so and fall back to web search rather than forcing a weak match."
    )]
    async fn search_posts(
        &self,
        Parameters(p): Parameters<SearchPostsParams>,
    ) -> Result<String, ErrorData> {
        // Tool bodies run SQL and (for search) ONNX inference while holding
        // the store guard — CPU-bound, blocking work that must not occupy
        // an async worker: under HTTP, concurrent sessions would starve the
        // runtime of workers for SSE keep-alives and shutdown.
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.search_posts_impl(p))
            .await
            .map_err(join_error)?
    }

    fn search_posts_impl(&self, p: SearchPostsParams) -> Result<String, ErrorData> {
        let limit = p.limit.unwrap_or(10).clamp(1, MAX_LIMIT);
        // scope: "" would silently behave as unscoped ("" prefixes every
        // id) — a blank almost always means an unset template variable.
        if p.scope.as_deref().is_some_and(|s| s.trim().is_empty()) {
            return Err(ErrorData::invalid_params(
                "scope must be a source id or doc-id prefix — omit it entirely to \
                 search the whole corpus",
                None,
            ));
        }
        // Chat has its own tool. A scope into it comes from a model that
        // learned the doc-id shape from a search_chat result; "no results"
        // would read as "no such chat", so say where to ask instead.
        let chat = self.chat_index(&self.store())?;
        if let Some(scope) = p.scope.as_deref().filter(|scope| chat.holds_scope(scope)) {
            if !self.offers_search_chat() {
                return Ok(format!(
                    "{scope:?} is Eth R&D Discord chat, which search_posts does not \
                     search. It was indexed after this server started; search_chat \
                     becomes available when the server is restarted."
                ));
            }
            let channel = scope
                .split('/')
                .nth(1)
                .filter(|channel| chat.channels.contains_key(*channel))
                .map(|channel| format!(" and channel: {channel:?}"))
                .unwrap_or_default();
            return Ok(format!(
                "{scope:?} is Eth R&D Discord chat, which search_posts does not search. \
                 Call search_chat with query: {:?}{channel}.",
                p.query
            ));
        }
        let point_at_chat = !chat.sources.is_empty() && self.offers_search_chat();
        let query_vec = match &self.embedder {
            Some(embedder) => Some(embedder.embed_query(&p.query).map_err(internal)?),
            None => None,
        };
        let store = self.store();
        // Chat never competes here — excluded while candidates are gathered,
        // not filtered from the results (see `SearchFilter`).
        let filter = SearchFilter {
            scope: p.scope.as_deref(),
            exclude_sources: &chat.sources,
        };
        let hits = store
            .hybrid_search_scoped(&p.query, query_vec.as_deref(), filter, limit)
            .map_err(internal)?;
        // Which of the query's terms matched nothing as written. Advisory:
        // a probe that fails costs the notice, never a search that worked.
        // Probed against what this search can return: a word that occurs
        // only in chat is absent here, and must be reported so.
        let unmatched = store.unmatched_terms(&p.query, &chat.sources).unwrap_or_default();
        let notice = absent_notice(&unmatched);
        let word_is_nowhere = unmatched.iter().any(|term| !term.absent_words.is_empty());
        if hits.is_empty() {
            // A scoped miss is usually a scope problem, not a coverage
            // problem — say so, or the client wrongly abandons the corpus.
            if let Some(scope) = &p.scope {
                let stats = store.source_stats().map_err(internal)?;
                let known: Vec<&str> = stats.iter().map(|s| s.id.as_str()).collect();
                let hint = if !known.iter().any(|id| scope.starts_with(id)) {
                    "the scope does not start with any indexed source id, so it can \
                     never match — retry without scope or fix it"
                } else if word_is_nowhere {
                    // The check below is corpus-wide. "Retry without scope"
                    // beside "the corpus does not hold it" is two orders at
                    // once, and the retry is the one this spares.
                    "the scope matched no documents for this query"
                } else {
                    "the scope matched no documents for this query — retry without \
                     scope before concluding the corpus lacks it"
                };
                let mut out = format!(
                    "No results for {:?} within scope {scope:?}: {hint}. Indexed \
                     sources: {}.",
                    p.query,
                    known.join(", ")
                );
                // The check is corpus-wide, so this spares the unscoped retry
                // when the word is nowhere at all.
                if let Some(notice) = &notice {
                    out.push('\n');
                    out.push_str(notice);
                }
                return Ok(out);
            }
            // Nothing here does not mean nothing in chat, which this search
            // left out on purpose.
            let chat = match point_at_chat {
                true => format!("\n{CHAT_POINTER}"),
                false => String::new(),
            };
            return Ok(match &notice {
                // The notice says what to do about the terms. "Try different
                // key terms" beside it would restart the loop it exists to end.
                Some(notice) => format!(
                    "No results in the corpus for {:?}.\n{notice}\nCoverage is a \
                     curated slice of the indexed sources (research forums, EIP/ERC and \
                     consensus specs, core-dev blogs) — fall back to web search for \
                     what it does not hold.{chat}",
                    p.query
                ),
                None => format!(
                    "No results in the corpus for {:?}. Coverage is a curated slice of \
                     the indexed sources (research forums, EIP/ERC and consensus specs, \
                     core-dev blogs) — try different key terms, or fall back to web \
                     search.{chat}",
                    p.query
                ),
            });
        }
        let mut out = format!("{} results for {:?}\n", hits.len(), p.query);
        // Directly under the header, before any result: a full page reads
        // as "found something" unless the response itself says which of the
        // query's terms matched nothing. A rule in the tool description
        // alone does not survive a long session.
        if let Some(notice) = &notice {
            out.push_str(notice);
            out.push('\n');
        }
        out.push_str(&render_hits(&store, &hits));
        out.push_str(
            "\nNext: get_post_context(doc_id) for the full text (with thread context \
             for forum posts); get_topic(doc_id) for a whole forum discussion; \
             find_similar(doc_id) for related work.",
        );
        if point_at_chat {
            out.push('\n');
            out.push_str(CHAT_POINTER);
        }
        if self.embedder.is_none() {
            out.push_str(
                "\nnote: corpus has no vector index — ranking is lexical-only \
                 (run `wikipethia embed`).",
            );
        }
        Ok(out)
    }

    #[tool(
        name = "search_chat",
        description = "Search day-by-day transcripts of Eth R&D Discord channels — where core developers and researchers argue protocol work in real time, weeks or months before it reaches a forum post, an EIP, or AllCoreDevs notes. Use it for what is being discussed now: the current state of a debate, who holds which position, what client teams reported from a devnet, or anything too recent for search_posts to hold. search_posts never returns chat, so a question about the latest discussion needs this tool as well. Pass channel to stay within one channel (the server instructions list them). Each result is one day of one channel or thread, with a doc_id, date, tier \"chat\" and a citable URL; get_post_context(doc_id) returns the full day. Chat is unedited and real-time: it shows where a debate stands, not what was decided — before calling something settled, confirm it with search_posts in an EIP, a spec, or AllCoreDevs notes, and say so when chat is the only source. Forward-looking dates in chat are projections as of the day they were written."
    )]
    async fn search_chat(
        &self,
        Parameters(p): Parameters<SearchChatParams>,
    ) -> Result<String, ErrorData> {
        // Blocking work off the async workers — see search_posts.
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.search_chat_impl(p))
            .await
            .map_err(join_error)?
    }

    fn search_chat_impl(&self, p: SearchChatParams) -> Result<String, ErrorData> {
        let limit = p.limit.unwrap_or(10).clamp(1, MAX_LIMIT);
        let chat = &self.chat_index(&self.store())?;
        // Not reachable through a client — the tool is not offered without
        // chat — but an answer beats a confusing empty search if it is.
        if chat.sources.is_empty() {
            return Ok("This corpus holds no Discord chat. search_posts covers \
                       everything it does hold."
                .to_string());
        }
        // A channel is matched whole. The scope ends in a slash so that
        // "pq-el" cannot reach into a channel named "pq-el-testing".
        let channel = p.channel.as_deref().map(|c| c.trim().trim_start_matches('#'));
        let scope = match channel {
            None => None,
            Some("") => {
                return Err(ErrorData::invalid_params(
                    "channel must be a channel name — omit it entirely to search \
                     every indexed channel",
                    None,
                ));
            }
            Some(channel) => match chat.channels.get(channel) {
                Some(source) => Some(format!("{source}/{channel}/")),
                None => {
                    return Ok(format!(
                        "No indexed Discord channel is called {channel:?}. Indexed \
                         channels: {}. Omit channel to search all of them.",
                        chat.channel_list()
                    ));
                }
            },
        };
        let within = channel.map(|c| format!(" in #{c}")).unwrap_or_default();
        let query_vec = match &self.embedder {
            Some(embedder) => Some(embedder.embed_query(&p.query).map_err(internal)?),
            None => None,
        };
        let store = self.store();
        // The mirror image of search_posts: everything that is not chat is
        // excluded, which holds for any number of chat sources.
        let filter = SearchFilter {
            scope: scope.as_deref(),
            exclude_sources: &chat.others,
        };
        let hits = store
            .hybrid_search_scoped(&p.query, query_vec.as_deref(), filter, limit)
            .map_err(internal)?;
        // The same probe search_posts runs, against chat alone: the vector
        // arm returns neighbours for a misspelled word here too. Worded for
        // where it looked — the word may well be in a forum post or an EIP.
        let notice = store
            .unmatched_terms(&p.query, &chat.others)
            .ok()
            .and_then(|unmatched| {
                absent_notice_for(&unmatched, "the indexed chat", "indexed chat transcript")
            });
        if hits.is_empty() {
            let notice = notice.map(|notice| format!("\n{notice}")).unwrap_or_default();
            return Ok(format!(
                "No Discord chat matched {:?}{within}.{notice}\nIndexed channels: {}. \
                 Chat covers only these channels; search_posts covers the forums, \
                 EIPs, specs and AllCoreDevs notes.",
                p.query,
                chat.channel_list()
            ));
        }
        let mut out = format!("{} chat results for {:?}{within}\n", hits.len(), p.query);
        if let Some(notice) = &notice {
            out.push_str(notice);
            out.push('\n');
        }
        out.push_str(&render_hits(&store, &hits));
        out.push_str(
            "\nNext: get_post_context(doc_id) for the whole day (long days page by \
             offset). Chat shows where a debate stands, not what was decided — \
             confirm with search_posts in an EIP, a spec, or AllCoreDevs notes \
             before calling anything settled.",
        );
        if self.embedder.is_none() {
            out.push_str(
                "\nnote: corpus has no vector index — ranking is lexical-only \
                 (run `wikipethia embed`).",
            );
        }
        Ok(out)
    }

    #[tool(
        name = "get_topic",
        description = "Fetch an entire discussion thread from the local corpus's forum sources (ethresear.ch, Ethereum Magicians): the original post in full, plus a one-line index of every reply (doc_id, author, date, opening words). Use this when a search_posts hit is a reply and you need the original post it responds to, or when you need the arc of the whole discussion — on these forums the objections, corrections, and author follow-ups in the replies routinely change the conclusions of the opening post. Pass the doc_id of ANY post in the thread (from search_posts results), or a numeric topic_id from a forum URL together with its source id (topic numbers collide across forums). Long threads are paged 50 replies at a time; pass reply_offset to continue. To read the full text of an interesting reply from the index, call get_post_context with that reply's doc_id. Forum threads only: EIPs, specs, blog articles, and Discord chat transcripts are standalone documents — get_post_context returns those in full."
    )]
    async fn get_topic(
        &self,
        Parameters(p): Parameters<GetTopicParams>,
    ) -> Result<String, ErrorData> {
        // Tool bodies run SQL and (for search) ONNX inference while holding
        // the store guard — CPU-bound, blocking work that must not occupy
        // an async worker: under HTTP, concurrent sessions would starve the
        // runtime of workers for SSE keep-alives and shutdown.
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.get_topic_impl(p))
            .await
            .map_err(join_error)?
    }

    fn get_topic_impl(&self, p: GetTopicParams) -> Result<String, ErrorData> {
        let store = self.store();
        let mut source_scope = p.source.clone();
        // A typo'd source must not masquerade as a missing topic.
        if let Some(src) = &source_scope {
            let stats = store.source_stats().map_err(internal)?;
            if !stats.iter().any(|s| &s.id == src) {
                return Err(ErrorData::invalid_params(
                    format!(
                        "unknown source {src:?} — known sources: {}",
                        stats.iter().map(|s| s.id.as_str()).collect::<Vec<_>>().join(", ")
                    ),
                    None,
                ));
            }
        }
        // A doc_id, when present, always pins the source — models routinely
        // pass doc_id AND topic_id together, and the doc is the stronger
        // signal.
        let tid: i64 = if let Some(doc_id) = &p.doc_id {
            let doc = store
                .get(doc_id)
                .map_err(internal)?
                .ok_or_else(|| unknown_doc(doc_id))?;
            source_scope = Some(doc.source.clone());
            match (p.topic_id, doc.meta.get("topic_id").and_then(Value::as_i64)) {
                (Some(tid), _) => tid as i64,
                (None, Some(tid)) => tid,
                // Standalone document: nothing thread-shaped to fetch —
                // redirect instead of erroring (models call this on every
                // interesting hit).
                (None, None) => {
                    return Ok(format!(
                        "{doc_id:?} is a standalone document ({}) — an article, \
                         specification, or chat transcript, not a forum thread, so there are no replies \
                         to fetch. Full text: get_post_context(\"{doc_id}\"). Related \
                         forum discussion: find_similar(\"{doc_id}\").",
                        doc.title,
                    ));
                }
            }
        } else if let Some(tid) = p.topic_id {
            tid as i64
        } else {
            return Err(ErrorData::invalid_params(
                "provide doc_id (from search_posts) or topic_id",
                None,
            ));
        };
        let mut posts = store
            .find_by_meta("topic_id", &Value::from(tid), source_scope.as_deref())
            .map_err(internal)?;
        if posts.is_empty() {
            return Err(ErrorData::invalid_params(
                format!("topic {tid} is not in the corpus"),
                None,
            ));
        }
        // Topic numbers collide across forums: an unscoped numeric id that
        // matches several sources is ambiguous, not mergeable.
        let mut hit_sources: Vec<&str> = posts.iter().map(|d| d.source.as_str()).collect();
        hit_sources.sort_unstable();
        hit_sources.dedup();
        if hit_sources.len() > 1 {
            return Err(ErrorData::invalid_params(
                format!(
                    "topic {tid} exists in multiple sources: {} — pass source, or the \
                     doc_id of a post in the thread you mean",
                    hit_sources.join(", ")
                ),
                None,
            ));
        }
        let source_id = hit_sources[0].to_string();
        let tier = store.source_tier(&source_id).map_err(internal)?;
        posts.sort_by_key(|d| {
            d.meta
                .get("post_number")
                .and_then(Value::as_u64)
                .unwrap_or(u64::MAX)
        });

        let op = &posts[0];
        let first = posts.iter().map(|d| d.published.as_str()).min().unwrap_or("");
        let last = posts.iter().map(|d| d.published.as_str()).max().unwrap_or("");
        let mut out = format!(
            "Topic {source_id}/{tid}: {}\n{} posts · {} – {} · {}\n\n── Original post ──\n{}\n\n{}\n",
            op.title,
            posts.len(),
            date(first),
            date(last),
            op.url,
            citation(&op.id, op.author.as_deref(), &op.published, tier.as_deref(), &op.url),
            // `window`, not truncate_block: get_post_context caps the OP at
            // the same OP_MAX_CHARS, so "call it for the full text" would
            // return this identical prefix — an 8k round trip that teaches
            // the model nothing. The offset hint is actionable immediately.
            window(&op.content, 0, OP_MAX_CHARS, &op.id),
        );

        let replies = &posts[1..];
        let offset = p.reply_offset.unwrap_or(0);
        if replies.is_empty() {
            out.push_str("\n(no replies)\n");
        } else if offset >= replies.len() {
            out.push_str(&format!(
                "\nreply_offset {offset} is beyond the last reply (the topic has {})\n",
                replies.len()
            ));
        } else {
            let end = (offset + REPLY_PAGE).min(replies.len());
            out.push_str(&format!(
                "\n── Replies {}–{} of {} ──\n",
                offset + 1,
                end,
                replies.len()
            ));
            for d in &replies[offset..end] {
                let pn = d
                    .meta
                    .get("post_number")
                    .and_then(Value::as_u64)
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "?".into());
                out.push_str(&format!(
                    "#{pn} · {} · {} · {} · {}\n",
                    d.id,
                    d.author.as_deref().unwrap_or("unknown"),
                    date(&d.published),
                    excerpt(&d.content, INDEX_EXCERPT_CHARS),
                ));
            }
            if end < replies.len() {
                out.push_str(&format!(
                    "(more replies: call again with reply_offset={end})\n"
                ));
            }
        }
        out.push_str("\nFull text of any reply: get_post_context with its doc_id.");
        Ok(out)
    }

    #[tool(
        name = "get_post_context",
        description = "Fetch one document from the local corpus. Forum posts (ethresear.ch, Ethereum Magicians) come with their immediate conversation — a few thread posts before and after; standalone documents (EIP/ERC specifications, consensus and execution-layer specs, Engine API specs, AllCoreDevs meeting notes, blog articles, Discord chat transcripts) come back on their own. A chat transcript is one day of one channel or thread; its other days are separate documents whose doc_ids differ only in the date. Short documents arrive whole; longer ones page, and long EIPs and consensus specs usually do: a response ending in a truncation notice names the exact offset to pass on the next call, and sections near the end (Security Considerations, appendix tables, later constant tables) are ONLY reachable by following it — do not conclude a document lacks a section from one page. Use this whenever a search_posts or find_similar snippet looks relevant: replies usually only make sense next to what they answer, and the snippet alone is not enough to quote or cite responsibly. Takes a doc_id as returned by search_posts, get_topic, or find_similar. Every post in the output carries author, published date, source tier, and a citable URL — cite that URL when you use the content. For the whole thread rather than a local window, use get_topic instead."
    )]
    async fn get_post_context(
        &self,
        Parameters(p): Parameters<GetPostContextParams>,
    ) -> Result<String, ErrorData> {
        // Tool bodies run SQL and (for search) ONNX inference while holding
        // the store guard — CPU-bound, blocking work that must not occupy
        // an async worker: under HTTP, concurrent sessions would starve the
        // runtime of workers for SSE keep-alives and shutdown.
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.get_post_context_impl(p))
            .await
            .map_err(join_error)?
    }

    fn get_post_context_impl(&self, p: GetPostContextParams) -> Result<String, ErrorData> {
        let store = self.store();
        let doc = store
            .get(&p.doc_id)
            .map_err(internal)?
            .ok_or_else(|| unknown_doc(&p.doc_id))?;
        // Standalone documents (EIP/ERC specs, consensus specs, blog
        // articles) have no thread — their context is themselves. Ok text,
        // not an error: search_posts' footer sends models here for every
        // hit, and instructions recover better than protocol failures.
        let Some(tid) = doc.meta.get("topic_id").and_then(Value::as_i64) else {
            let tier = store.source_tier(&doc.source).map_err(internal)?;
            // Spec status comes from EIP frontmatter, which ingest strips
            // out of `content` — without this line a model reading the full
            // text can never learn whether the spec is Draft or Final.
            let status = spec_status(&doc.meta)
                .map(|s| format!("\nStatus: {s}"))
                .unwrap_or_default();
            let body = window(&doc.content, p.offset.unwrap_or(0), OP_MAX_CHARS, &doc.id);
            // The header must not promise completeness a paged body does
            // not deliver: a model that anchors on "full text follows"
            // will report a section absent when it is merely on page 2.
            let complete = doc.content.chars().count() <= OP_MAX_CHARS;
            let header = if complete {
                "Standalone document (not a forum thread) — full text follows."
            } else {
                "Standalone document (not a forum thread) — too long for one \
                 response; this is one page of it (see the offset note below)."
            };
            return Ok(format!(
                "{header}\n\n── {} ──\n{}{status}\n\n{body}\n\n\
                 Related forum discussion: find_similar(\"{}\").",
                doc.title,
                citation(&doc.id, doc.author.as_deref(), &doc.published, tier.as_deref(), &doc.url),
                doc.id,
            ));
        };
        let target_pn = doc
            .meta
            .get("post_number")
            .and_then(Value::as_u64)
            .map(|n| n.to_string())
            .unwrap_or_else(|| "?".into());

        // Scoped to the anchor doc's source — topic ids collide across forums.
        let mut posts = store
            .find_by_meta("topic_id", &Value::from(tid), Some(&doc.source))
            .map_err(internal)?;
        let tier = store.source_tier(&doc.source).map_err(internal)?;
        posts.sort_by_key(|d| {
            d.meta
                .get("post_number")
                .and_then(Value::as_u64)
                .unwrap_or(u64::MAX)
        });
        let pos = posts
            .iter()
            .position(|d| d.id == p.doc_id)
            .ok_or_else(|| internal(CoreError::Parse("post missing from own thread".into())))?;

        // Window by position, not post_number arithmetic — deleted posts
        // leave gaps in the numbering.
        let offset = p.offset.unwrap_or(0);
        // Continuation pages carry the requested post alone: neighbors are
        // context for a first read, and re-sending them costs ~7.5k chars
        // per page while pushing the paging hint away from the tail, where
        // the tool description promises it.
        let paging = offset > 0;
        let before = if paging { 0 } else { p.before.unwrap_or(2).min(MAX_CONTEXT) };
        let after = if paging { 0 } else { p.after.unwrap_or(3).min(MAX_CONTEXT) };
        let start = pos.saturating_sub(before);
        let end = (pos + after + 1).min(posts.len());

        let mut out = if paging {
            format!("Thread: {} (topic {tid}) — post #{target_pn}, continued\n", doc.title)
        } else {
            format!(
                "Thread: {} (topic {tid}, {} posts) — posts around #{target_pn}\n",
                doc.title,
                posts.len()
            )
        };
        // Posts stay in thread order — a reply next to what it answers is
        // the reason this tool exists.
        let mut shown_end = 0usize;
        let mut truncated = false;
        for (index, d) in posts[start..end].iter().enumerate() {
            let absolute = start + index;
            let pn = d
                .meta
                .get("post_number")
                .and_then(Value::as_u64)
                .map(|n| n.to_string())
                .unwrap_or_else(|| "?".into());
            let is_requested = absolute == pos;
            let marker = if is_requested { "  ◀ requested post" } else { "" };
            // The requested post pages through `offset` (its truncation
            // hint must not point back at this same call); neighbors keep
            // the tighter cap and the truncate_block hint, which is
            // accurate for them: requesting that doc really does show more.
            let body = if is_requested {
                let total = d.content.chars().count();
                shown_end = (offset + OP_MAX_CHARS).min(total);
                truncated = shown_end < total;
                window(&d.content, offset, OP_MAX_CHARS, &d.id)
            } else {
                truncate_block(&d.content, NEIGHBOR_MAX_CHARS, &d.id)
            };
            out.push_str(&format!(
                "\n── #{pn} · {} ──{marker}\n{body}\n",
                citation(&d.id, d.author.as_deref(), &d.published, tier.as_deref(), &d.url),
            ));
        }
        // Trailing neighbors would otherwise bury the requested post's
        // paging hint under THEIR hints, which name different doc_ids —
        // a model reading the tail to continue would follow the wrong one.
        if !paging {
            out.push_str("\nMore: raise before/after, or get_topic for the full thread index.");
        }
        if truncated {
            out.push_str(&format!(
                "\nPost #{target_pn} is truncated above: call get_post_context with \
                 doc_id={}, offset={shown_end} to continue reading it.",
                p.doc_id
            ));
        }
        Ok(out)
    }

    #[tool(
        name = "find_similar",
        description = "Find documents in the local corpus (research forums, EIP/ERC and consensus specs, blogs) that are semantically similar to a given one — nearest neighbors by embedding, not keyword overlap, including across sources. Use it to explore outward from a good hit: parallel proposals, competing mechanisms, the standards discussion of a research idea, and later posts revisiting the same design space share ideas but often not vocabulary, so keyword search misses them. Takes the doc_id of any document (from search_posts, get_topic, or get_post_context) and returns scored results with doc_id, author, published date, source tier, and citable URL. Comparing published dates across the results is the fastest way to trace how a line of research evolved and which design superseded which. Very short posts carry no embedding and return no neighbors — fall back to search_posts with the post's key phrases."
    )]
    async fn find_similar(
        &self,
        Parameters(p): Parameters<FindSimilarParams>,
    ) -> Result<String, ErrorData> {
        // Tool bodies run SQL and (for search) ONNX inference while holding
        // the store guard — CPU-bound, blocking work that must not occupy
        // an async worker: under HTTP, concurrent sessions would starve the
        // runtime of workers for SSE keep-alives and shutdown.
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.find_similar_impl(p))
            .await
            .map_err(join_error)?
    }

    fn find_similar_impl(&self, p: FindSimilarParams) -> Result<String, ErrorData> {
        let limit = p.limit.unwrap_or(10).clamp(1, MAX_LIMIT);
        let store = self.store();
        let doc = store
            .get(&p.doc_id)
            .map_err(internal)?
            .ok_or_else(|| unknown_doc(&p.doc_id))?;
        // Chat is reachable through search_chat alone. From a day of chat
        // this therefore returns what the rest of the corpus holds on the
        // same subject, which is the useful direction anyway.
        let chat_sources = chat_source_ids(&store.source_stats().map_err(internal)?);
        let Some(hits) = store
            .similar_docs(&p.doc_id, limit, &chat_sources)
            .map_err(internal)?
        else {
            // An expected state, not an error — the model recovers better
            // from instructions than from a protocol failure.
            return Ok(if store.embedding_count().map_err(internal)? == 0 {
                "The corpus has no vector index, so similarity search is unavailable — \
                 run `wikipethia embed` to build it. Meanwhile, search_posts still works."
                    .to_string()
            } else {
                format!(
                    "{:?} is too short to carry an embedding — try search_posts with \
                     its key phrases instead.",
                    p.doc_id
                )
            });
        };
        if hits.is_empty() {
            return Ok("No neighbors found.".to_string());
        }
        let mut out = format!(
            "Posts similar to {} — \"{}\" ({}, {}):\n",
            p.doc_id,
            doc.title,
            doc.author.as_deref().unwrap_or("unknown"),
            date(&doc.published),
        );
        for (i, hit) in hits.iter().enumerate() {
            let label = store
                .get(&hit.doc_id)
                .ok()
                .flatten()
                .map(|d| post_label(&d.meta))
                .filter(|l| !l.is_empty())
                .map(|l| format!(" — {l}"))
                .unwrap_or_default();
            out.push_str(&format!(
                "\n{}. {}{label} · similarity {:.2}\n   {}\n   {}\n",
                i + 1,
                hit.title,
                hit.score,
                citation(
                    &hit.doc_id,
                    hit.author.as_deref(),
                    &hit.published,
                    hit.tier.as_deref(),
                    &hit.url
                ),
                excerpt(&hit.snippet, RESULT_EXCERPT_CHARS),
            ));
        }
        Ok(out)
    }

    #[tool(
        name = "lookup_spec",
        description = "Look up an exact identifier in the canonical Ethereum specifications held in the local corpus: a constant's value (MAX_EFFECTIVE_BALANCE, MIN_SLASHING_PENALTY_QUOTIENT), a spec function's Python body (process_deposit, get_validator_churn_limit), or an ERC's Solidity declaration and magic values (isValidSignature, permit, previewRedeem, MAGICVALUE). Reach for it on \"what exactly does this return / what is the selector / what value must I compare against\" questions: those answers are short literals like 0x1626ba7e that free-text search cannot retrieve at all, and the declaration comes back with the doc comment stating the MUST. Use this INSTEAD of search_posts whenever the question names a specific spec identifier — free-text search stems identifiers apart and ranks forum discussion above the defining document; this tool reads the spec documents themselves and returns every definition with a citable URL. Matching is case-sensitive and substring-based on the identifier, which matters: forks often introduce suffixed variants rather than redefining a name (MAX_EFFECTIVE_BALANCE_ELECTRA), so a base-name query intentionally returns the variants too — compare the fork labels in the citations to pick the right one, and don't assume the newest fork redefines every constant. Definitions that are byte-identical across fork directories are returned ONCE, followed by a line naming the other forks that share them (\"identical in 13 other documents: amsterdam, bpo1, …\") — so a fork listed there is not missing, it simply agrees. Read two separate blocks for the same identifier as a real divergence between those forks, and the fork labels as the authoritative list of who has which version. Pass fork (a spec directory name — consensus-layer forks like \"electra\" or \"phase0\", execution-layer forks like \"cancun\", \"prague\", \"osaka\") to put that fork's copy first and cite it directly; other forks' definitions still follow, because the value a fork actually uses is often inherited from an earlier one or lives under a suffixed name. Returns nothing for concepts or prose — for those use search_posts."
    )]
    async fn lookup_spec(
        &self,
        Parameters(p): Parameters<LookupSpecParams>,
    ) -> Result<String, ErrorData> {
        // Tool bodies run SQL and (for search) ONNX inference while holding
        // the store guard — CPU-bound, blocking work that must not occupy
        // an async worker: under HTTP, concurrent sessions would starve the
        // runtime of workers for SSE keep-alives and shutdown.
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.lookup_spec_impl(p))
            .await
            .map_err(join_error)?
    }

    fn lookup_spec_impl(&self, p: LookupSpecParams) -> Result<String, ErrorData> {
        let name = p.name.trim();
        if name.is_empty() {
            return Err(ErrorData::invalid_params("name must be a spec identifier", None));
        }
        // A blank fork is almost always an unset template variable; failing
        // loudly beats emitting the misleading "not in fork \"\"" preamble.
        if p.fork.as_deref().is_some_and(|f| f.trim().is_empty()) {
            return Err(ErrorData::invalid_params(
                "fork must be a spec directory name like \"electra\" — omit it entirely \
                 to search all forks",
                None,
            ));
        }
        let store = self.store();
        // Spec-tier sources by manifest tier — never a hardcoded source list.
        let stats = store.source_stats().map_err(internal)?;
        let spec_sources: Vec<String> = stats
            .iter()
            .filter(|s| s.tier.as_deref() == Some("spec"))
            .map(|s| s.id.clone())
            .collect();
        if spec_sources.is_empty() {
            return Ok("No spec-tier sources are indexed in this corpus — lookup_spec \
                       has nothing to read. Use search_posts instead."
                .to_string());
        }
        let docs = store.docs_containing(name, &spec_sources).map_err(internal)?;

        // One entry per *distinct definition*, not per document. The
        // executable spec keeps a near-identical copy of each function per
        // fork directory, so an unfiltered lookup emits the same body a
        // dozen-plus times, byte-identical down to the docstring. Collapsing
        // them is not only cheaper — it is what makes genuine divergence
        // *visible*, instead of something the reader has to find by diffing
        // near-identical blocks by eye.
        //
        // `body` is the whole rendered definition minus its citation, so it
        // is the grouping key: anything textually identical merges, anything
        // that differs at all stays its own entry. No fork-order table, no
        // inheritance model — the text decides, which is the same reason M10
        // declined to resolve fork inheritance.
        let fork_needle = p.fork.as_deref().map(|f| format!("/{f}/"));
        let mut blocks: Vec<Definition> = Vec::new();
        let mut by_key: HashMap<String, usize> = HashMap::new();
        let mut push_keyed = |in_fork: bool,
                              is_fn: bool,
                              exact: bool,
                              key: String,
                              body: String,
                              doc_id: &str,
                              cite: String| {
            match by_key.get(&key) {
                Some(&at) => {
                    let d: &mut Definition = &mut blocks[at];
                    // A group is fork-preferred, or exact, if ANY of its
                    // members is: the fork the caller asked for must still
                    // sort first even when an earlier fork produced the
                    // identical body that now represents the group.
                    if in_fork && !d.in_fork {
                        d.in_fork = true;
                        d.cite = cite.clone();
                        // The representative body must come from the fork the
                        // caller asked about — for a truncated function its
                        // continuation hint names a doc_id, and that hint has
                        // to point at the fork being read, not at whichever
                        // one happened to be parsed first.
                        d.body = body;
                        d.also.push(std::mem::replace(&mut d.doc_id, doc_id.to_string()));
                    } else {
                        d.also.push(doc_id.to_string());
                    }
                    d.exact |= exact;
                }
                None => {
                    by_key.insert(key, blocks.len());
                    blocks.push(Definition {
                        in_fork,
                        is_fn,
                        exact,
                        body,
                        doc_id: doc_id.to_string(),
                        cite,
                        also: Vec::new(),
                    });
                }
            }
        };
        for doc in &docs {
            // Every doc came from a tier="spec" source by construction —
            // no per-doc tier query needed.
            let cite = citation(&doc.id, doc.author.as_deref(), &doc.published, Some("spec"), &doc.url);
            // An EIP/ERC definition's authority hinges on its status
            // (Withdrawn vs Final) — the same field the temporal-trap
            // labels exist for; a lookup result must not hide it.
            let status = spec_status(&doc.meta)
                .map(|s| format!(" [status: {s}]"))
                .unwrap_or_default();
            let in_fork = fork_needle.as_deref().is_some_and(|f| doc.id.contains(f));
            // Constant tables, plus Solidity `constant` state variables —
            // the shape that carries an ERC's magic values and selectors,
            // which no table in these documents ever states.
            let constants = spec::constants(&doc.content)
                .into_iter()
                .chain(spec::solidity_constants(&doc.content));
            for c in constants {
                if !c.name.contains(name) {
                    continue;
                }
                let desc = c.description.map(|d| format!(" — {d}")).unwrap_or_default();
                let rendered = format!("{} = {}{desc}{status}", c.name, c.value);
                push_keyed(
                    in_fork,
                    false,
                    c.name == name,
                    // A constant renders no doc-specific hint, so its text is
                    // its own identity.
                    rendered.clone(),
                    rendered,
                    &doc.id,
                    cite.clone(),
                );
            }
            // A .py document IS Python; everything else is prose that may
            // quote Python or Solidity inside fences. The ERCs are the
            // Solidity half and state their normative surface there.
            let functions = if doc.id.ends_with(".py") {
                spec::functions_in_python(&doc.content)
            } else {
                spec::functions(&doc.content)
                    .into_iter()
                    .chain(spec::solidity_declarations(&doc.content))
                    .collect()
            };
            for f in functions {
                if !f.name.contains(name) {
                    continue;
                }
                let label = f.heading.map(|h| format!(" [{h}]")).unwrap_or_default();
                // A long body's continuation hint must land the model ON
                // the function, not on character 0 of a 78k-char spec —
                // locate the `def` line and hand get_post_context its
                // offset. Byte→char conversion because offsets are chars.
                let code = if f.code.chars().count() <= FUNCTION_MAX_CHARS {
                    f.code.clone()
                } else {
                    let head: String = f.code.chars().take(FUNCTION_MAX_CHARS).collect();
                    let at = f
                        .code
                        .lines()
                        .next()
                        .and_then(|def| doc.content.find(def))
                        .map(|byte| doc.content[..byte].chars().count());
                    match at {
                        Some(at) => format!(
                            "{}\n… [function truncated — call get_post_context with \
                             doc_id={}, offset={at} to read it in the spec]",
                            head.trim_end(),
                            doc.id
                        ),
                        None => format!("{}\n… [function truncated]", head.trim_end()),
                    }
                };
                push_keyed(
                    in_fork,
                    true,
                    f.name == name,
                    // Identity is the *untruncated* source. The rendered body
                    // carries a "call get_post_context with doc_id=…" hint
                    // naming the document it came from, so grouping on the
                    // rendered text would make every fork's copy of a long
                    // function unique — defeating the collapse on exactly the
                    // functions where it saves the most.
                    format!("{}{label}{status}{}\n{}", f.name, f.language, f.code),
                    format!(
                        "{}{label}{status}\n```{}\n{code}\n```",
                        f.name, f.language
                    ),
                    &doc.id,
                    cite.clone(),
                );
            }
        }

        if blocks.is_empty() {
            return Ok(format!(
                "No spec definition matches {name:?}. Identifiers are case-sensitive \
                 and matched verbatim (constants LIKE_THIS, functions like_this) — \
                 check the spelling, or use search_posts for concept-level questions."
            ));
        }

        // Fork-preferred first, then exact-name before variants, constants
        // before functions; stable within groups (docs arrive id-ordered).
        blocks.sort_by_key(|d| (!d.in_fork, d.is_fn, !d.exact));
        let total = blocks.len();
        let shown = total.min(MAX_DEFINITIONS);
        let mut out = match (&p.fork, blocks.first()) {
            (Some(fork), Some(d)) if !d.in_fork => format!(
                "No definition matching {name:?} inside fork {fork:?} — fork \
                 directories only carry what they change, so the governing \
                 definition is usually inherited or suffixed. Definitions found \
                 elsewhere:\n"
            ),
            (Some(fork), _) => format!(
                "Definitions matching {name:?} — fork {fork:?} first, then other \
                 documents (inherited/suffixed definitions often govern):\n"
            ),
            (None, _) => format!("Definitions matching {name:?} across the spec corpus:\n"),
        };
        for d in blocks.iter().take(shown) {
            out.push('\n');
            out.push_str(&d.body);
            out.push('\n');
            out.push_str(&format!("   {}\n", d.cite));
            // Identical elsewhere: name the forks rather than repeat the body.
            // This is the line that turns "24 near-identical blocks the reader
            // must diff by eye" into "these forks agree, that one differs".
            if let Some(line) = shared_by(&d.also, &d.doc_id) {
                out.push_str(&format!("   {line}\n"));
            }
        }
        if shown < total {
            out.push_str(&format!(
                "\n({} more definitions matched — pass `fork` to select one fork's \
                 copy, or narrow the name.)",
                total - shown
            ));
        }
        Ok(out)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for CorpusServer {
    fn get_info(&self) -> ServerInfo {
        let mut info = ServerInfo::default();
        info.capabilities = ServerCapabilities::builder().enable_tools().build();
        info.instructions = Some(self.instructions.to_string());
        info
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wikipethia_core::Document;
    use serde_json::{Map, json};

    fn post(topic_id: u64, post_number: u64, content: &str) -> Document {
        let mut meta = Map::new();
        meta.insert("topic_id".into(), json!(topic_id));
        meta.insert("post_number".into(), json!(post_number));
        Document {
            id: format!("ethresearch/post/{topic_id}{post_number:03}"),
            source: "ethresearch".into(),
            url: format!("https://ethresear.ch/t/{topic_id}/{post_number}"),
            title: format!("Topic {topic_id}"),
            author: Some("tester".into()),
            published: "2024-05-01T00:00:00Z".into(),
            content: content.into(),
            meta,
        }
    }

    /// Topic 7 with post_numbers 1, 2, 5, 6 (3–4 deleted) and topic 8 with
    /// one post; no embedder.
    fn server() -> CorpusServer {
        let mut store = Store::open_in_memory().unwrap();
        store
            .upsert(&[
                post(7, 1, "the original zorbling proposal, at length"),
                post(7, 2, "first reply about zorbling"),
                post(7, 5, "later reply, numbering gap before it"),
                post(7, 6, "final reply"),
                post(8, 1, "an unrelated flumph topic"),
            ])
            .unwrap();
        CorpusServer::new(store, None).unwrap()
    }

    /// A magicians post whose topic_id collides with ethresearch's topic 7.
    fn magicians_post(post_number: u64, content: &str) -> Document {
        let mut d = post(7, post_number, content);
        d.id = format!("ethmagicians/post/9{post_number:03}");
        d.source = "ethmagicians".into();
        d.url = format!("https://ethereum-magicians.org/t/7/{post_number}");
        d
    }

    fn colliding_server() -> CorpusServer {
        let mut store = Store::open_in_memory().unwrap();
        store
            .upsert(&[
                post(7, 1, "the original zorbling proposal, at length"),
                post(7, 2, "first reply about zorbling"),
                magicians_post(1, "an unrelated magicians EIP discussion"),
                magicians_post(2, "magicians reply"),
            ])
            .unwrap();
        store
            .upsert_source("ethresearch", "https://ethresear.ch", "research")
            .unwrap();
        store
            .upsert_source("ethmagicians", "https://ethereum-magicians.org", "standards")
            .unwrap();
        CorpusServer::new(store, None).unwrap()
    }

    #[test]
    fn colliding_topic_ids_error_without_scope_and_resolve_with_it() {
        let s = colliding_server();
        // Bare numeric topic id across two forums: refuse to merge.
        let err = s
            .get_topic_impl(GetTopicParams {
                doc_id: None,
                topic_id: Some(7),
                source: None,
                reply_offset: None,
            })
            .unwrap_err();
        assert!(err.message.contains("ethmagicians"), "{}", err.message);
        assert!(err.message.contains("ethresearch"), "{}", err.message);

        // Scoped by source param: single forum.
        let out = s
            .get_topic_impl(GetTopicParams {
                doc_id: None,
                topic_id: Some(7),
                source: Some("ethmagicians".into()),
                reply_offset: None,
            })
            .unwrap();
        assert!(out.contains("Topic ethmagicians/7"));
        assert!(out.contains("magicians EIP discussion"));
        assert!(!out.contains("zorbling"));
        assert!(out.contains("standards"), "tier missing from citation");

        // Anchored by doc_id: the doc's source wins, no ambiguity.
        let out = s
            .get_topic_impl(GetTopicParams {
                doc_id: Some("ethresearch/post/7002".into()),
                topic_id: None,
                source: None,
                reply_offset: None,
            })
            .unwrap();
        assert!(out.contains("Topic ethresearch/7"));
        assert!(!out.contains("magicians"));

        // doc_id passed ALONGSIDE topic_id still pins the source — models
        // routinely send both.
        let out = s
            .get_topic_impl(GetTopicParams {
                doc_id: Some("ethresearch/post/7002".into()),
                topic_id: Some(7),
                source: None,
                reply_offset: None,
            })
            .unwrap();
        assert!(out.contains("Topic ethresearch/7"));

        // A typo'd source names the real ones instead of "not in corpus".
        let err = s
            .get_topic_impl(GetTopicParams {
                doc_id: None,
                topic_id: Some(7),
                source: Some("ethereum-magicians".into()),
                reply_offset: None,
            })
            .unwrap_err();
        assert!(err.message.contains("known sources"), "{}", err.message);
        assert!(err.message.contains("ethmagicians"), "{}", err.message);

        // get_post_context stays inside the anchor doc's forum too.
        let out = s
            .get_post_context_impl(GetPostContextParams {
                doc_id: "ethmagicians/post/9001".into(),
                before: None,
                after: None,
                offset: None,
            })
            .unwrap();
        assert!(out.contains("magicians"));
        assert!(!out.contains("zorbling"));
        assert!(out.contains("standards"), "tier missing from citation");
    }

    /// Two forks of a spec doc plus an EIP, all tier "spec", and one forum
    /// post that mentions the constant but must never surface in lookups.
    fn spec_server() -> CorpusServer {
        let phase0 = "# Phase0 -- The Beacon Chain\n\n\
            | Name | Value |\n| - | - |\n\
            | `MAX_WIDGET_BALANCE` | `Gwei(2**5 * 10**9)` (= 32,000,000,000) |\n\n\
            ###### `process_widget`\n\n\
            ```python\ndef process_widget(state: BeaconState) -> None:\n    pass\n```\n";
        let electra = "# Electra -- The Beacon Chain\n\n\
            | Name | Value | Description |\n| - | - | - |\n\
            | `MAX_WIDGET_BALANCE_ELECTRA` | `Gwei(2**11 * 10**9)` | Compounding widgets |\n\n\
            ###### Modified `process_widget`\n\n\
            ```python\ndef process_widget(state: BeaconState) -> None:\n    return None\n```\n";
        let mut store = Store::open_in_memory().unwrap();
        let doc = |id: &str, source: &str, content: &str| Document {
            id: id.into(),
            source: source.into(),
            url: format!("https://example.com/{id}"),
            title: "spec doc".into(),
            author: None,
            published: "2026-01-01T00:00:00Z".into(),
            content: content.into(),
            meta: Map::new(),
        };
        let mut eip = doc(
            "eips/eip-9999",
            "eips",
            "| Name | Value |\n| - | - |\n| `MAX_WIDGET_BALANCE_ELECTRA` | `Gwei(2**11 * 10**9)` (2048 ETH) |",
        );
        eip.meta.insert("status".into(), json!("Withdrawn"));
        store
            .upsert(&[
                doc("specs/specs/phase0/beacon-chain", "specs", phase0),
                doc("specs/specs/electra/beacon-chain", "specs", electra),
                eip,
                doc("ethresearch/post/1", "ethresearch", "forum chatter on MAX_WIDGET_BALANCE"),
            ])
            .unwrap();
        store.upsert_source("specs", "https://example.com/specs", "spec").unwrap();
        store.upsert_source("eips", "https://example.com/eips", "spec").unwrap();
        store
            .upsert_source("ethresearch", "https://ethresear.ch", "research")
            .unwrap();
        CorpusServer::new(store, None).unwrap()
    }

    #[test]
    fn lookup_spec_returns_fork_first_with_variants_and_citations() {
        let s = spec_server();
        let out = s
            .lookup_spec_impl(LookupSpecParams {
                name: "MAX_WIDGET_BALANCE".into(),
                fork: Some("electra".into()),
            })
            .unwrap();
        // Electra's suffixed variant leads; phase0's base value follows.
        let electra_pos = out.find("MAX_WIDGET_BALANCE_ELECTRA").expect("variant present");
        let phase0_pos = out.find("(= 32,000,000,000)").expect("base value present");
        assert!(electra_pos < phase0_pos, "fork-preferred ordering:\n{out}");
        assert!(out.contains("Compounding widgets"), "description kept");
        assert!(out.contains("https://example.com/specs/specs/phase0/beacon-chain"));
        // Research-tier mentions never masquerade as definitions.
        assert!(!out.contains("ethresear.ch"), "forum leaked into spec lookup:\n{out}");
    }

    /// The executable spec copies each function into every fork directory,
    /// so an unfiltered lookup used to return one body per *directory*
    /// (`calculate_base_fee_per_gas`: 14 byte-identical copies, 29,721
    /// characters). Identical bodies collapse to one, naming the forks that
    /// share it.
    #[test]
    fn identical_definitions_collapse_and_name_the_forks_sharing_them() {
        let s = repeated_fork_server();
        let out = s
            .lookup_spec_impl(LookupSpecParams {
                name: "calculate_widget_fee".into(),
                fork: None,
            })
            .unwrap();
        // Four directories, two distinct implementations: two bodies, not four.
        assert_eq!(
            out.matches("def calculate_widget_fee").count(),
            2,
            "one body per DISTINCT implementation, not per document:\n{out}"
        );
        assert!(
            out.contains("identical in 2 other documents: paris, shanghai"),
            "the forks sharing a body are named:\n{out}"
        );
    }

    /// The other half, and the reason collapsing is a legibility fix and not
    /// just a token saving: a fork that genuinely diverges must still stand
    /// alone, rather than being folded in with the ones that agree.
    #[test]
    fn a_diverging_fork_is_not_collapsed_away() {
        let s = repeated_fork_server();
        let out = s
            .lookup_spec_impl(LookupSpecParams {
                name: "calculate_widget_fee".into(),
                fork: None,
            })
            .unwrap();
        assert!(out.contains("return 1"), "the shared body survives:\n{out}");
        assert!(
            out.contains("return 2"),
            "the divergent fork keeps its own body:\n{out}"
        );
        // And it is not silently attributed to the group that agrees.
        let shared = out.find("identical in 2 other documents").unwrap();
        let divergent = out.find("return 2").unwrap();
        assert!(divergent > shared, "divergent body listed separately:\n{out}");
    }

    /// A document that declares one identifier twice with the same body used
    /// to report *itself* as another document that agrees — cited from
    /// erc-7417 and then "identical in 1 other document: ercs/erc-7417".
    /// The line is a factual claim a model will repeat, so it must never
    /// overstate how widely a definition is shared.
    #[test]
    fn a_document_is_never_listed_as_agreeing_with_itself() {
        let mut store = Store::open_in_memory().unwrap();
        // One fence, the same declaration twice — erc-7417's real shape.
        let content = "# Spec\n\n```solidity\npragma solidity ^0.8.0;\n\
             function widgetOf(address a) external view returns (uint256);\n\
             function widgetOf(address a) external view returns (uint256);\n```\n";
        store
            .upsert(&[Document {
                id: "ercs/erc-7417".into(),
                source: "ercs".into(),
                url: "https://example.com/erc-7417".into(),
                title: "spec".into(),
                author: None,
                published: "2026-01-01T00:00:00Z".into(),
                content: content.into(),
                meta: Map::new(),
            }])
            .unwrap();
        store.upsert_source("ercs", "https://example.com", "spec").unwrap();
        let out = CorpusServer::new(store, None)
            .unwrap()
            .lookup_spec_impl(LookupSpecParams { name: "widgetOf".into(), fork: None })
            .unwrap();
        assert!(
            !out.contains("identical in"),
            "a document cannot agree with itself:\n{out}"
        );
    }

    /// The count and the names must describe the same set. Fork labels are
    /// deduped, so counting raw entries printed "identical in 2 other
    /// documents: cancun" when two files under one fork shared a definition.
    #[test]
    fn the_count_matches_the_names_when_fork_labels_collide() {
        let body = "# Fork\n\n```python\ndef widget_fee(x: Uint) -> Uint:\n    return 1\n```\n";
        let mut store = Store::open_in_memory().unwrap();
        let doc = |id: &str| Document {
            id: id.into(),
            source: "specs".into(),
            url: format!("https://example.com/{id}"),
            title: "spec doc".into(),
            author: None,
            published: "2026-01-01T00:00:00Z".into(),
            content: body.into(),
            meta: Map::new(),
        };
        // Two DIFFERENT documents, both under forks/cancun — one label.
        store
            .upsert(&[
                doc("specs/forks/cancun/fork"),
                doc("specs/forks/cancun/vm/gas"),
                doc("specs/forks/prague/fork"),
            ])
            .unwrap();
        store.upsert_source("specs", "https://example.com", "spec").unwrap();
        let out = CorpusServer::new(store, None)
            .unwrap()
            .lookup_spec_impl(LookupSpecParams { name: "widget_fee".into(), fork: None })
            .unwrap();
        let line = out
            .lines()
            .find(|l| l.contains("identical in"))
            .expect("all three share one body");
        // Two labels would collapse to one "cancun", so it falls back to ids.
        assert!(line.contains("identical in 2 other documents"), "{line}");
        assert!(
            line.contains("specs/forks/cancun/vm/gas"),
            "colliding labels must fall back to doc ids: {line}"
        );
    }

    /// Three fork directories: two carrying a byte-identical function and one
    /// that changed it.
    fn repeated_fork_server() -> CorpusServer {
        let body = |ret: &str| {
            format!(
                "# Fork\n\n```python\ndef calculate_widget_fee(x: Uint) -> Uint:\n    return {ret}\n```\n"
            )
        };
        let mut store = Store::open_in_memory().unwrap();
        let doc = |id: &str, content: String| Document {
            id: id.into(),
            source: "specs".into(),
            url: format!("https://example.com/{id}"),
            title: "spec doc".into(),
            author: None,
            published: "2026-01-01T00:00:00Z".into(),
            content,
            meta: Map::new(),
        };
        store
            .upsert(&[
                doc("specs/forks/london/fork", body("1")),
                doc("specs/forks/paris/fork", body("1")),
                // Deliberately id-ordered between two agreeing forks, so the
                // grouping cannot be an artefact of contiguous input.
                doc("specs/forks/prague/fork", body("2")),
                doc("specs/forks/shanghai/fork", body("1")),
            ])
            .unwrap();
        store.upsert_source("specs", "https://example.com/specs", "spec").unwrap();
        CorpusServer::new(store, None).unwrap()
    }

    #[test]
    fn lookup_spec_finds_functions_with_their_spec_labels() {
        let s = spec_server();
        let out = s
            .lookup_spec_impl(LookupSpecParams {
                name: "process_widget".into(),
                fork: None,
            })
            .unwrap();
        assert!(out.contains("```python"), "{out}");
        assert!(out.contains("def process_widget"));
        assert!(out.contains("Modified `process_widget`"), "spec label kept:\n{out}");
    }

    #[test]
    fn lookup_spec_miss_is_instructional_not_an_error() {
        let s = spec_server();
        let out = s
            .lookup_spec_impl(LookupSpecParams {
                name: "NO_SUCH_NAME".into(),
                fork: None,
            })
            .unwrap();
        assert!(out.contains("case-sensitive"), "{out}");
        // A fork with no in-fork match still reports elsewhere-definitions.
        let out = s
            .lookup_spec_impl(LookupSpecParams {
                name: "MAX_WIDGET_BALANCE".into(),
                fork: Some("fulu".into()),
            })
            .unwrap();
        assert!(out.contains("No definition matching"), "{out}");
        assert!(out.contains("inherited"), "explains fork inheritance:\n{out}");
        assert!(out.contains("MAX_WIDGET_BALANCE"), "still shows definitions");
    }

    #[test]
    fn lookup_spec_labels_definitions_with_spec_status() {
        let s = spec_server();
        let out = s
            .lookup_spec_impl(LookupSpecParams {
                name: "MAX_WIDGET_BALANCE".into(),
                fork: None,
            })
            .unwrap();
        // The Withdrawn EIP's definition must not read like a Final one.
        assert!(out.contains("[status: Withdrawn]"), "{out}");
        // Consensus-spec docs carry no status meta — no empty label.
        assert!(!out.contains("[status: ]"), "{out}");
    }

    #[test]
    fn blank_fork_and_scope_are_loud_errors() {
        let s = spec_server();
        assert!(s
            .lookup_spec_impl(LookupSpecParams {
                name: "MAX_WIDGET_BALANCE".into(),
                fork: Some("  ".into()),
            })
            .is_err());
        assert!(s
            .search_posts_impl(SearchPostsParams {
                query: "widget".into(),
                limit: None,
                scope: Some("".into()),
            })
            .is_err());
    }

    #[test]
    fn scoped_empty_results_explain_the_scope() {
        let s = spec_server();
        // Valid scope, no matches there, and the word does exist elsewhere
        // (a forum post): advise retrying unscoped.
        let out = s
            .search_posts_impl(SearchPostsParams {
                query: "chatter".into(),
                limit: None,
                scope: Some("eips".into()),
            })
            .unwrap();
        assert!(out.contains("within scope"), "{out}");
        assert!(out.contains("retry without"), "{out}");
        // A word that is in no document at all: the retry would find
        // nothing, and the reply says so instead of ordering it.
        let out = s
            .search_posts_impl(SearchPostsParams {
                query: "flumph".into(),
                limit: None,
                scope: Some("eips".into()),
            })
            .unwrap();
        assert!(out.contains("within scope"), "{out}");
        assert!(!out.contains("retry without"), "{out}");
        assert!(out.contains("Not in the corpus: \"flumph\""), "{out}");
        // A scope matching no indexed source id: say it can never match.
        let out = s
            .search_posts_impl(SearchPostsParams {
                query: "widget".into(),
                limit: None,
                scope: Some("consensus-specs".into()),
            })
            .unwrap();
        assert!(out.contains("never match"), "{out}");
        assert!(out.contains("ethresearch"), "lists indexed sources: {out}");
    }

    #[test]
    fn long_standalone_documents_page_through_offset() {
        let mut store = Store::open_in_memory().unwrap();
        let long = format!("HEAD-MARKER {} TAIL-MARKER", "filler word ".repeat(1_000));
        store
            .upsert(&[Document {
                id: "eips/eip-9998".into(),
                source: "eips".into(),
                url: "https://example.com/eip-9998".into(),
                title: "Long spec".into(),
                author: None,
                published: "2026-01-01T00:00:00Z".into(),
                content: long.clone(),
                meta: Map::new(),
            }])
            .unwrap();
        let s = CorpusServer::new(store, None).unwrap();
        let page1 = s
            .get_post_context_impl(GetPostContextParams {
                doc_id: "eips/eip-9998".into(),
                before: None,
                after: None,
                offset: None,
            })
            .unwrap();
        assert!(page1.contains("HEAD-MARKER"));
        assert!(!page1.contains("TAIL-MARKER"), "12k chars must not fit one page");
        // The hint must NOT be the circular "call get_post_context for the
        // full text" — it names the next offset.
        // Slice by chars, not bytes: the output carries …, –, and ── , so
        // a byte slice would panic instead of printing this diagnostic.
        let tail: String = page1.chars().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect();
        assert!(!page1.contains("for the full text"), "{tail}");
        let next = page1
            .split("offset=")
            .nth(1)
            .and_then(|s| s.split(' ').next())
            .and_then(|s| s.parse::<usize>().ok())
            .expect("continuation offset in hint");
        let page2 = s
            .get_post_context_impl(GetPostContextParams {
                doc_id: "eips/eip-9998".into(),
                before: None,
                after: None,
                offset: Some(next),
            })
            .unwrap();
        let head: String = page2.chars().take(200).collect();
        assert!(page2.contains("continuing from character"), "{head}");
        assert!(page2.contains("TAIL-MARKER"), "second page reaches the tail");
    }

    #[test]
    fn the_header_only_promises_full_text_when_it_delivers_it() {
        let mut store = Store::open_in_memory().unwrap();
        let doc = |id: &str, content: String| Document {
            id: id.into(),
            source: "eips".into(),
            url: format!("https://example.com/{id}"),
            title: "Spec".into(),
            author: None,
            published: "2026-01-01T00:00:00Z".into(),
            content,
            meta: Map::new(),
        };
        store
            .upsert(&[
                doc("eips/eip-1000", "short and complete".into()),
                doc("eips/eip-1001", "filler word ".repeat(1_000)),
            ])
            .unwrap();
        let s = CorpusServer::new(store, None).unwrap();
        let params = |id: &str| GetPostContextParams {
            doc_id: id.into(),
            before: None,
            after: None,
            offset: None,
        };
        let short = s.get_post_context_impl(params("eips/eip-1000")).unwrap();
        assert!(short.contains("full text follows"), "{short}");
        let long = s.get_post_context_impl(params("eips/eip-1001")).unwrap();
        assert!(!long.contains("full text follows"), "header must not promise completeness");
        assert!(long.contains("one page of it"), "{}", long.chars().take(200).collect::<String>());
    }

    #[test]
    fn a_long_thread_post_gets_a_tail_pointer_to_its_own_continuation() {
        let mut store = Store::open_in_memory().unwrap();
        store
            .upsert(&[
                post(7, 1, "the original zorbling proposal"),
                post(7, 2, &format!("HEAD {} TAIL", "long reply text ".repeat(700))),
                post(7, 3, "a short following reply"),
            ])
            .unwrap();
        let s = CorpusServer::new(store, None).unwrap();
        let page1 = s
            .get_post_context_impl(GetPostContextParams {
                doc_id: "ethresearch/post/7002".into(),
                before: None,
                after: None,
                offset: None,
            })
            .unwrap();
        // Neighbors are present on page 1, and the LAST thing in the
        // response points at the requested post, not at a neighbor.
        assert!(page1.contains("ethresearch/post/7003"), "neighbors on page 1");
        let tail: String = page1.chars().rev().take(200).collect::<Vec<_>>().into_iter().rev().collect();
        assert!(tail.contains("doc_id=ethresearch/post/7002"), "tail points at requested: {tail}");
        let next: usize = tail
            .split("offset=")
            .nth(1)
            .and_then(|s| s.trim_end_matches(" to continue reading it.").parse().ok())
            .expect("offset in tail pointer");
        // Page 2 is the requested post alone — no neighbor re-send.
        let page2 = s
            .get_post_context_impl(GetPostContextParams {
                doc_id: "ethresearch/post/7002".into(),
                before: None,
                after: None,
                offset: Some(next),
            })
            .unwrap();
        assert!(page2.contains("continued"), "{}", page2.chars().take(120).collect::<String>());
        assert!(page2.contains("TAIL"), "second page reaches the end");
        assert!(!page2.contains("ethresearch/post/7003"), "neighbors suppressed while paging");
    }

    #[test]
    fn search_posts_scope_narrows_results() {
        let s = spec_server();
        let out = s
            .search_posts_impl(SearchPostsParams {
                query: "MAX_WIDGET_BALANCE".into(),
                limit: None,
                scope: Some("ethresearch".into()),
            })
            .unwrap();
        assert!(out.contains("ethresearch/post/1"), "{out}");
        assert!(!out.contains("eips/eip-9999"), "scope leaked:\n{out}");
    }

    #[tokio::test]
    async fn async_tool_wrappers_round_trip_via_spawn_blocking() {
        let s = server();
        let out = s
            .search_posts(Parameters(SearchPostsParams {
                query: "zorbling".into(),
                limit: Some(1),
                scope: None,
            }))
            .await
            .unwrap();
        assert!(out.contains("results for"), "{out}");
    }

    #[test]
    fn search_posts_output_carries_citations_and_footer() {
        let s = server();
        let out = s
            .search_posts_impl(SearchPostsParams {
                query: "zorbling".into(),
                limit: Some(2),
                scope: None,
            })
            .unwrap();
        assert!(out.contains("ethresearch/post/7001"));
        assert!(out.contains("https://ethresear.ch/t/7/1"));
        assert!(out.contains("2024-05-01"));
        assert!(out.contains("original post") || out.contains("reply #"));
        assert!(out.contains("lexical-only"), "no-embedder note missing");
        // limit honored: at most 2 numbered entries.
        assert!(!out.contains("\n3. "));
    }

    /// The line sits directly under the header, names only the word that
    /// is nowhere, and leaves the results in place.
    #[test]
    fn search_posts_names_query_words_no_document_contains() {
        let out = server()
            .search_posts_impl(SearchPostsParams {
                query: "zorbling wexlurb".into(),
                limit: None,
                scope: None,
            })
            .unwrap();
        let notice = out.lines().nth(1).unwrap();
        assert!(notice.starts_with("Not in the corpus: \"wexlurb\" — "), "{out}");
        assert!(!notice.contains("zorbling"), "{out}");
        assert!(out.contains("ethresearch/post/7001"), "results still follow:\n{out}");
    }

    /// Both words occur, in different topics, so search returns hits for
    /// the quoted phrase. The response says the phrase has no exact match —
    /// and does not call words that are in the corpus absent.
    #[test]
    fn search_posts_flags_a_quoted_phrase_whose_words_only_occur_apart() {
        let out = server()
            .search_posts_impl(SearchPostsParams {
                query: "\"zorbling flumph\"".into(),
                limit: None,
                scope: None,
            })
            .unwrap();
        let notice = out.lines().nth(1).unwrap();
        assert!(notice.starts_with("No exact match: \"zorbling flumph\" — "), "{out}");
        assert!(!out.contains("Not in the corpus"), "{out}");
        assert!(out.contains("\n1. "), "{out}");
    }

    /// Two indexed words joined by a slash are one token to search, and
    /// that token matches nothing. Calling it absent sent agents away from
    /// a corpus that held both halves.
    #[test]
    fn search_posts_does_not_call_a_joined_token_absent() {
        let out = server()
            .search_posts_impl(SearchPostsParams {
                query: "zorbling/flumph reply".into(),
                limit: None,
                scope: None,
            })
            .unwrap();
        let notice = out.lines().nth(1).unwrap();
        assert!(notice.starts_with("No exact match: \"zorbling/flumph\" — "), "{out}");
        assert!(notice.contains("Search the words separately"), "{out}");
        assert!(!out.contains("Not in the corpus"), "{out}");
    }

    #[test]
    fn search_posts_has_no_absent_line_when_every_term_matched() {
        let out = server()
            .search_posts_impl(SearchPostsParams {
                query: "\"zorbling proposal\" reply".into(),
                limit: None,
                scope: None,
            })
            .unwrap();
        assert!(!out.contains("Not in the corpus"), "{out}");
        assert!(!out.contains("No exact match"), "{out}");
    }

    /// A reply with no results used to say "try different key terms" even
    /// when the only term is in no document — the reword loop, invited.
    #[test]
    fn search_posts_empty_result_carries_the_line_and_drops_the_reword_advice() {
        let s = server();
        let out = s
            .search_posts_impl(SearchPostsParams {
                query: "wexlurb".into(),
                limit: None,
                scope: None,
            })
            .unwrap();
        assert!(out.contains("Not in the corpus: \"wexlurb\""), "{out}");
        assert!(!out.contains("try different key terms"), "{out}");

        // Scoped: the check is corpus-wide, so the reader learns the word is
        // nowhere without first retrying unscoped.
        let scoped = s
            .search_posts_impl(SearchPostsParams {
                query: "wexlurb".into(),
                limit: None,
                scope: Some("ethresearch/post/8".into()),
            })
            .unwrap();
        assert!(scoped.contains("within scope"), "{scoped}");
        assert!(scoped.contains("Not in the corpus: \"wexlurb\""), "{scoped}");
        // …and is not told to make that retry in the same breath.
        assert!(!scoped.contains("retry without scope"), "{scoped}");

        // A scoped miss whose words do exist elsewhere keeps the retry advice.
        let elsewhere = s
            .search_posts_impl(SearchPostsParams {
                query: "zorbling".into(),
                limit: None,
                scope: Some("ethresearch/post/8".into()),
            })
            .unwrap();
        assert!(elsewhere.contains("retry without scope"), "{elsewhere}");
    }

    #[test]
    fn search_posts_survives_a_nul_in_the_query() {
        let out = server()
            .search_posts_impl(SearchPostsParams {
                query: "zorbling\u{0}proposal".into(),
                limit: None,
                scope: None,
            })
            .unwrap();
        assert!(out.contains("results for"), "{out}");
    }

    /// A query with nothing searchable in it names no term, so the reply
    /// keeps its general advice. ("wexlurb" would take the other arm: a
    /// named absent word, and no "try different key terms" beside it.)
    #[test]
    fn search_posts_empty_result_suggests_fallback() {
        let out = server()
            .search_posts_impl(SearchPostsParams {
                query: "???".into(),
                limit: None,
                scope: None,
            })
            .unwrap();
        assert!(out.contains("try different key terms"), "{out}");
        assert!(out.contains("fall back to web search"), "{out}");
        assert!(!out.contains("Not in the corpus"), "{out}");
    }

    #[test]
    fn get_topic_by_reply_doc_id_recovers_the_op() {
        let s = server();
        let out = s
            .get_topic_impl(GetTopicParams {
                doc_id: Some("ethresearch/post/7005".into()),
                topic_id: None,
                source: None,
                reply_offset: None,
            })
            .unwrap();
        assert!(out.contains("Original post"));
        assert!(out.contains("the original zorbling proposal"));
        assert!(out.contains("#2 · ethresearch/post/7002"));
        // Sorted despite the numbering gap.
        let p2 = out.find("#2 ·").unwrap();
        let p5 = out.find("#5 ·").unwrap();
        assert!(p2 < p5);
    }

    #[test]
    fn get_topic_by_topic_id_and_unknowns() {
        let s = server();
        assert!(
            s.get_topic_impl(GetTopicParams {
                doc_id: None,
                topic_id: Some(8),
                source: None,
                reply_offset: None,
            })
            .unwrap()
            .contains("flumph")
        );
        assert!(
            s.get_topic_impl(GetTopicParams {
                doc_id: None,
                topic_id: Some(404),
                source: None,
                reply_offset: None,
            })
            .is_err()
        );
        assert!(
            s.get_topic_impl(GetTopicParams {
                doc_id: None,
                topic_id: None,
                source: None,
                reply_offset: None,
            })
            .is_err()
        );
    }

    #[test]
    fn get_topic_pages_long_reply_lists() {
        let mut store = Store::open_in_memory().unwrap();
        let mut docs = vec![post(9, 1, "op")];
        for n in 2..=62 {
            docs.push(post(9, n, "reply"));
        }
        store.upsert(&docs).unwrap();
        let s = CorpusServer::new(store, None).unwrap();
        let page1 = s
            .get_topic_impl(GetTopicParams {
                doc_id: None,
                topic_id: Some(9),
                source: None,
                reply_offset: None,
            })
            .unwrap();
        assert!(page1.contains("Replies 1–50 of 61"));
        assert!(page1.contains("reply_offset=50"));
        let page2 = s
            .get_topic_impl(GetTopicParams {
                doc_id: None,
                topic_id: Some(9),
                source: None,
                reply_offset: Some(50),
            })
            .unwrap();
        assert!(page2.contains("Replies 51–61 of 61"));
        assert!(!page2.contains("more replies"));
    }

    #[test]
    fn get_post_context_windows_by_position_across_gaps() {
        let s = server();
        let out = s
            .get_post_context_impl(GetPostContextParams {
                doc_id: "ethresearch/post/7005".into(),
                before: Some(1),
                after: Some(1),
                offset: None,
            })
            .unwrap();
        // Positional neighbors of #5 are #2 and #6, not #4.
        assert!(out.contains("── #2 ·"));
        assert!(out.contains("── #5 ·"));
        assert!(out.contains("── #6 ·"));
        assert!(!out.contains("── #1 ·"));
        assert!(out.contains("◀ requested post"));
    }

    #[test]
    fn get_post_context_rejects_unknown_doc() {
        let err = server()
            .get_post_context_impl(GetPostContextParams {
                doc_id: "ethresearch/post/404404".into(),
                before: None,
                after: None,
                offset: None,
            })
            .unwrap_err();
        assert!(err.message.contains("not in the corpus"));
    }

    /// A standalone (non-thread) document — an EIP, spec, or blog article.
    fn standalone_doc() -> Document {
        Document {
            id: "eips/eip-9999".into(),
            source: "eips".into(),
            url: "https://eips.ethereum.org/EIPS/eip-9999".into(),
            title: "EIP-9999: Zorbling Precompile".into(),
            author: Some("someauthor".into()),
            published: "2026-01-01T00:00:00Z".into(),
            content: "The zorbling precompile enables efficient zorbling on L1.".into(),
            meta: Map::new(),
        }
    }

    #[test]
    fn get_post_context_returns_standalone_documents_whole() {
        let mut store = Store::open_in_memory().unwrap();
        store.upsert(&[standalone_doc()]).unwrap();
        store
            .upsert_source("eips", "https://github.com/ethereum/EIPs", "spec")
            .unwrap();
        let s = CorpusServer::new(store, None).unwrap();
        let out = s
            .get_post_context_impl(GetPostContextParams {
                doc_id: "eips/eip-9999".into(),
                before: None,
                after: None,
                offset: None,
            })
            .unwrap();
        assert!(out.contains("Standalone document"), "{out}");
        assert!(out.contains("zorbling precompile enables"), "full text present");
        assert!(out.contains("spec"), "tier in citation");
        assert!(out.contains("find_similar"), "redirect hint present");
    }

    #[test]
    fn get_topic_redirects_for_standalone_documents() {
        let mut store = Store::open_in_memory().unwrap();
        store.upsert(&[standalone_doc()]).unwrap();
        let s = CorpusServer::new(store, None).unwrap();
        let out = s
            .get_topic_impl(GetTopicParams {
                doc_id: Some("eips/eip-9999".into()),
                topic_id: None,
                source: None,
                reply_offset: None,
            })
            .unwrap();
        assert!(out.contains("standalone document"), "{out}");
        assert!(out.contains("get_post_context"), "{out}");
    }

    /// A day of Discord chat, as the discord_archive adapter shapes it: no
    /// author, no topic_id, the channel and date in the title.
    fn chat_doc(channel: &str, date: &str, content: &str) -> Document {
        let mut meta = Map::new();
        meta.insert("channel".into(), json!(channel));
        Document {
            id: format!("ethrnd/{channel}/{date}"),
            source: "ethrnd".into(),
            url: format!(
                "https://github.com/ethereum/eth-rnd-archive/blob/master/{channel}/{date}.json"
            ),
            title: format!("#{channel} — {date}"),
            author: None,
            published: format!("{date}T00:00:05Z"),
            content: content.into(),
            meta,
        }
    }

    fn chat_day() -> Document {
        chat_doc(
            "pq-cl",
            "2026-11-24",
            "**vladimir_ea** · 00:00\nits time before the attestation deadline",
        )
    }

    /// One forum post and three days of chat that all say "zorbling" — the
    /// chat says it louder — across channels whose names share a prefix.
    fn chat_server() -> CorpusServer {
        let mut store = Store::open_in_memory().unwrap();
        store
            .upsert_source("ethresearch", "https://ethresear.ch", "research")
            .unwrap();
        store
            .upsert_source("ethrnd", "https://github.com/ethereum/eth-rnd-archive", "chat")
            .unwrap();
        store
            .upsert(&[
                post(7, 1, "the original zorbling proposal, at length"),
                chat_doc("pq-el", "2026-11-24", "**a** · 00:23\nzorbling zorbling zorbling, again"),
                chat_doc("pq-el-testing", "2026-11-25", "**b** · 09:00\nzorbling on the devnet"),
                chat_day(),
            ])
            .unwrap();
        CorpusServer::new(store, None).unwrap()
    }

    fn search_posts(s: &CorpusServer, query: &str, scope: Option<&str>) -> String {
        s.search_posts_impl(SearchPostsParams {
            query: query.into(),
            limit: None,
            scope: scope.map(str::to_string),
        })
        .unwrap()
    }

    fn search_chat(s: &CorpusServer, query: &str, channel: Option<&str>) -> String {
        s.search_chat_impl(SearchChatParams {
            query: query.into(),
            channel: channel.map(str::to_string),
            limit: None,
        })
        .unwrap()
    }

    /// The point of the separate tool: chat that matches better than the
    /// forum post still does not appear, and the response says where it is.
    #[test]
    fn search_posts_never_returns_chat() {
        let out = search_posts(&chat_server(), "zorbling", None);
        assert!(out.contains("ethresearch/post/7001"), "{out}");
        assert!(!out.contains("ethrnd/"), "{out}");
        assert!(out.contains("1 results"), "{out}");
        assert!(out.contains("call search_chat"), "{out}");

        // A miss says so too: nothing here is not nothing in chat.
        let out = search_posts(&chat_server(), "attestation deadline", None);
        assert!(out.starts_with("No results"), "{out}");
        assert!(out.contains("call search_chat"), "{out}");
    }

    /// "Not in the corpus" means not in what this search can return. A word
    /// that occurs only in chat is absent to search_posts — the case the
    /// notice exists for — and search_chat runs the same probe over chat.
    #[test]
    fn the_absent_word_notice_follows_what_each_tool_can_return() {
        let mut store = Store::open_in_memory().unwrap();
        store
            .upsert_source("ethresearch", "https://ethresear.ch", "research")
            .unwrap();
        store
            .upsert_source("ethrnd", "https://github.com/ethereum/eth-rnd-archive", "chat")
            .unwrap();
        store
            .upsert(&[
                post(7, 1, "the original zorbling proposal, at length"),
                chat_doc("pq-el", "2026-12-02", "**b** · 07:51\nnope one moemnt maybe my audio"),
            ])
            .unwrap();
        let s = CorpusServer::new(store, None).unwrap();

        // "moemnt" exists, but only in chat.
        let out = search_posts(&s, "moemnt zorbling", None);
        assert!(out.contains("Not in the corpus: \"moemnt\""), "{out}");
        let out = search_chat(&s, "moemnt", None);
        assert!(!out.contains("Not in"), "{out}");
        // "zorbling" exists, but only outside chat — and search_chat says
        // where it looked rather than that the corpus lacks it.
        let out = search_chat(&s, "zorbling moemnt", None);
        assert!(out.contains("Not in the indexed chat: \"zorbling\""), "{out}");
        assert!(out.contains("no indexed chat transcript contains"), "{out}");
        assert!(!out.contains("the corpus"), "says where it looked, not more: {out}");
        assert!(!search_posts(&s, "zorbling", None).contains("Not in"));
    }

    /// `update` writes to the database under a running server. A server
    /// that decided at startup which sources are chat would serve a newly
    /// indexed one through search_posts until someone restarted it.
    #[test]
    fn chat_indexed_after_startup_is_still_kept_out_of_search_posts() {
        let s = server();
        assert!(!s.offers_search_chat());
        {
            let mut store = s.store();
            store
                .upsert_source("ethrnd", "https://github.com/ethereum/eth-rnd-archive", "chat")
                .unwrap();
            store
                .upsert(&[chat_doc("pq-el", "2026-11-24", "**a** · 00:23\nzorbling zorbling zorbling")])
                .unwrap();
        }
        let out = search_posts(&s, "zorbling", None);
        assert!(!out.contains("ethrnd/"), "{out}");
        assert!(out.contains("ethresearch/post/"), "{out}");
        // The tool list is fixed for the session, so nothing points at a
        // tool this session was never offered.
        assert!(!out.contains("search_chat"), "{out}");
        let out = search_posts(&s, "zorbling", Some("ethrnd/pq-el"));
        assert!(out.contains("when the server is restarted"), "{out}");
    }

    /// A corpus without chat says nothing about it, anywhere.
    #[test]
    fn a_corpus_without_chat_never_mentions_it() {
        let s = server();
        assert!(!search_posts(&s, "zorbling", None).contains("search_chat"));
        assert!(!search_posts(&s, "nothingmatchesthis", None).contains("search_chat"));
        assert!(!s.instructions.contains("search_chat"));
        assert!(!s.tool_router.has_route("search_chat"));
        assert!(s.tool_router.list_all().iter().all(|tool| tool.name != "search_chat"));
        // The other tools are still there.
        assert!(s.tool_router.has_route("search_posts"));

        let with_chat = chat_server();
        assert!(with_chat.tool_router.has_route("search_chat"));
        assert!(with_chat.tool_router.list_all().iter().any(|tool| tool.name == "search_chat"));
    }

    /// A scope into chat comes from a model that learned the id shape from
    /// a search_chat result. "No results" would read as "no such chat".
    #[test]
    fn a_chat_scope_on_search_posts_points_at_search_chat() {
        let s = chat_server();
        let out = search_posts(&s, "zorbling", Some("ethrnd/pq-el"));
        assert!(out.contains("search_chat"), "{out}");
        assert!(out.contains("channel: \"pq-el\""), "{out}");
        assert!(!out.contains("results for"), "{out}");
        // The whole source, or a deeper path: still chat.
        assert!(search_posts(&s, "zorbling", Some("ethrnd")).contains("search_chat"));
        assert!(
            search_posts(&s, "zorbling", Some("ethrnd/pq-el/2026-11-24")).contains("search_chat")
        );
        // A source that merely starts the same way is not chat: it gets an
        // ordinary scoped search, which here finds nothing.
        let out = search_posts(&s, "zorbling", Some("ethrnd2"));
        assert!(out.starts_with("No results for"), "{out}");
        assert!(!out.contains("is Eth R&D Discord chat"), "{out}");
    }

    #[test]
    fn search_chat_returns_only_chat_and_scopes_a_channel_exactly() {
        let s = chat_server();
        let out = search_chat(&s, "zorbling", None);
        assert!(out.starts_with("2 chat results"), "{out}");
        assert!(out.contains("ethrnd/pq-el/2026-11-24"), "{out}");
        assert!(out.contains("ethrnd/pq-el-testing/2026-11-25"), "{out}");
        assert!(!out.contains("ethresearch/"), "{out}");
        assert!(out.contains("chat"), "tier in citation: {out}");
        assert!(out.contains("not what was decided"), "{out}");

        // "pq-el" must not reach into "pq-el-testing". A leading '#' is fine.
        for channel in ["pq-el", "#pq-el"] {
            let out = search_chat(&s, "zorbling", Some(channel));
            assert!(out.starts_with("1 chat results"), "{out}");
            assert!(out.contains("in #pq-el"), "{out}");
            assert!(out.contains("ethrnd/pq-el/2026-11-24"), "{out}");
            assert!(!out.contains("pq-el-testing/"), "{out}");
        }

        // A channel that is not indexed answers with the ones that are.
        let out = search_chat(&s, "zorbling", Some("pq-networking"));
        assert!(out.contains("No indexed Discord channel"), "{out}");
        assert!(out.contains("pq-cl, pq-el, pq-el-testing"), "{out}");
        // A miss names them as well, and where everything else lives.
        let out = search_chat(&s, "nothingmatchesthis", None);
        assert!(out.contains("No Discord chat matched"), "{out}");
        assert!(out.contains("search_posts"), "{out}");
        // A blank channel is an unset template variable, not "all channels".
        assert!(
            s.search_chat_impl(SearchChatParams {
                query: "zorbling".into(),
                channel: Some("  ".into()),
                limit: None,
            })
            .is_err()
        );
    }

    /// The instructions introduce search_chat, name the channels it covers,
    /// and carry the same caution its description does.
    #[test]
    fn the_instructions_introduce_search_chat_and_its_channels() {
        let s = chat_server();
        assert!(s.instructions.contains("search_chat covers"), "{}", s.instructions);
        assert!(s.instructions.contains("(pq-cl, pq-el, pq-el-testing)"), "{}", s.instructions);
        assert!(s.instructions.contains("search_posts and find_similar never return chat"));
        assert!(s.instructions.contains("not what was decided"));
        assert!(s.instructions.contains("github.com/ethereum/eth-rnd-archive (tier: chat)"));
    }

    /// A chat day has no thread to fetch and no author to print: both tools
    /// must treat it as the standalone document it is, tier and URL intact.
    #[test]
    fn a_chat_day_is_served_as_a_standalone_document() {
        let mut store = Store::open_in_memory().unwrap();
        store
            .upsert_source("ethrnd", "https://github.com/ethereum/eth-rnd-archive", "chat")
            .unwrap();
        store.upsert(&[chat_day()]).unwrap();
        let s = CorpusServer::new(store, None).unwrap();

        let out = s
            .get_post_context_impl(GetPostContextParams {
                doc_id: "ethrnd/pq-cl/2026-11-24".into(),
                before: None,
                after: None,
                offset: None,
            })
            .unwrap();
        assert!(out.contains("Standalone document"), "{out}");
        assert!(out.contains("attestation deadline"), "{out}");
        assert!(out.contains("chat"), "tier in citation: {out}");
        assert!(out.contains("blob/master/pq-cl/2026-11-24.json"), "{out}");

        let out = s
            .get_topic_impl(GetTopicParams {
                doc_id: Some("ethrnd/pq-cl/2026-11-24".into()),
                topic_id: None,
                source: None,
                reply_offset: None,
            })
            .unwrap();
        assert!(out.contains("chat transcript"), "{out}");
    }

    #[test]
    fn find_similar_without_vector_space_is_friendly_text() {
        let out = server()
            .find_similar_impl(FindSimilarParams {
                doc_id: "ethresearch/post/7001".into(),
                limit: None,
            })
            .unwrap();
        assert!(out.contains("wikipethia embed"));
    }
}
