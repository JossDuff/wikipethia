//! HTTP client, rate limiting, and fetch adapters. All network access lives here.

pub mod adapter;
pub mod client;
pub mod discord_archive;
pub mod discourse;
pub mod error;
pub mod feed;
pub mod forkcast;
pub mod html;
pub mod page;
pub mod repo;
pub mod sync;
mod xml;

pub use adapter::{Adapter, DiscourseAdapter};
pub use client::{Clock, HttpClient, RealClock};
pub use discord_archive::DiscordArchiveAdapter;
pub use error::FetchError;
pub use feed::FeedAdapter;
pub use forkcast::ForkcastAdapter;
pub use page::PageAdapter;
pub use repo::{RepoAdapter, TRACK_DEFAULT};
pub use sync::{Fetcher, SyncIntent, SyncOptions, SyncState, SyncStats, sync, sync_topic};
