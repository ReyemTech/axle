//! The `axl move` archive format: newline-delimited JSON, uncompressed.
//!
//! ```text
//! {"type":"manifest","format":"axle-archive","format_version":1,"axle_version":"…",…}
//! {"type":"row","table":"projects","row":{"id":"…","key":"…",…}}
//! …                                   (every exported table, in dependency order)
//! {"type":"end","rows":1234}
//! ```
//!
//! The manifest says what follows (record counts per table, the source's migration
//! versions, its highest outbox seq) and what does not (the tables left out, whether token
//! hashes are included). The `end` line proves the stream was not cut short; an import that
//! reaches the end of input without it, or whose counts disagree with the manifest, rolls
//! back. Rows are written and read one line at a time, so neither side holds a table in
//! memory. See `docs/superpowers/specs/2026-11-29-move-design.md`.

use std::collections::BTreeMap;

use async_trait::async_trait;
use axum::body::Bytes;
use futures_util::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::store::StoreResult;
use crate::store::archive::{
    ArchiveFault, ArchiveRow, ArchiveSchema, ArchiveSink, ArchiveSnapshot, ArchiveSource, Decision,
    TABLES, exported_tables, ts_text,
};

/// The `format` every archive names.
pub const FORMAT: &str = "axle-archive";
/// Bumped when the line layout changes incompatibly.
pub const FORMAT_VERSION: u32 = 1;
/// This build's version, which an archive must match to import.
pub const AXLE_VERSION: &str = env!("CARGO_PKG_VERSION");
/// The longest line an importer accepts (a row with a large task body or message).
pub const MAX_LINE: usize = 16 * 1024 * 1024;

/// The first line of an archive.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    pub format: String,
    pub format_version: u32,
    pub axle_version: String,
    /// The source's applied migration versions, ascending.
    pub migrations: Vec<i64>,
    /// When the export started (UTC RFC 3339).
    pub created_at: String,
    /// The source backend (`sqlite` or `postgres`), for the record only.
    pub source_backend: String,
    /// Exported tables in the order their rows follow.
    pub tables: Vec<String>,
    /// Rows per exported table.
    pub counts: BTreeMap<String, u64>,
    /// The source's highest outbox seq; the target's outbox counter moves past it.
    pub outbox_seq: i64,
    /// `tokens.hash` holds each token's SHA-256 hash, so machines keep working once they
    /// point at the target. An importer that must not take credentials (a hosted service,
    /// say) can drop the `tokens` rows' hashes when this is true; nothing else depends on it.
    pub token_hashes_included: bool,
    /// Tables deliberately not in the archive, with why (rebuilt or skipped).
    pub excluded: BTreeMap<String, String>,
}

impl Manifest {
    pub fn new(
        snapshot: &ArchiveSnapshot,
        source_backend: &str,
        now: time::OffsetDateTime,
    ) -> Self {
        Self {
            format: FORMAT.to_string(),
            format_version: FORMAT_VERSION,
            axle_version: AXLE_VERSION.to_string(),
            migrations: snapshot.migrations.clone(),
            created_at: ts_text(now),
            source_backend: source_backend.to_string(),
            tables: exported_tables().map(|(t, _)| t.to_string()).collect(),
            counts: snapshot.counts.clone(),
            outbox_seq: snapshot.outbox_seq,
            token_hashes_included: true,
            excluded: TABLES
                .iter()
                .filter_map(|t| match t.decision {
                    Decision::Export(_) => None,
                    Decision::Rebuilt(why) => Some((t.name.to_string(), format!("rebuilt: {why}"))),
                    Decision::Skipped(why) => Some((t.name.to_string(), format!("skipped: {why}"))),
                })
                .collect(),
        }
    }

    /// Total rows the archive holds.
    pub fn total(&self) -> u64 {
        self.counts.values().sum()
    }

    /// Why this archive cannot be imported into a server with `ours`, if it cannot.
    pub fn incompatibility(&self, ours: &ArchiveSchema) -> Option<String> {
        if self.format != FORMAT || self.format_version != FORMAT_VERSION {
            return Some(format!(
                "archive format {} v{} is not {FORMAT} v{FORMAT_VERSION}",
                self.format, self.format_version
            ));
        }
        if self.axle_version != AXLE_VERSION {
            return Some(format!(
                "the archive comes from Axle {} but this server runs {AXLE_VERSION}; run the \
                 same version on both",
                self.axle_version
            ));
        }
        if self.migrations != ours.migrations {
            return Some(format!(
                "the archive's migrations ({}) differ from this server's ({}); run the same \
                 version on both",
                versions_text(&self.migrations),
                versions_text(&ours.migrations)
            ));
        }
        None
    }
}

fn versions_text(v: &[i64]) -> String {
    match (v.first(), v.last()) {
        (Some(a), Some(b)) => format!("{} versions, {a}..{b}", v.len()),
        _ => "none".to_string(),
    }
}

/// One archive line.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Line {
    Manifest(Manifest),
    Row { table: String, row: ArchiveRow },
    End { rows: u64 },
}

fn encode(line: &Line) -> Bytes {
    let mut v = serde_json::to_vec(line).expect("archive lines serialise");
    v.push(b'\n');
    Bytes::from(v)
}

/// The export side: writes lines into a channel the response body streams from. A closed
/// channel (the client went away) stops the export.
pub struct ChannelSink {
    tx: mpsc::Sender<Result<Bytes, std::io::Error>>,
    source_backend: String,
    now: time::OffsetDateTime,
    rows: u64,
}

impl ChannelSink {
    pub fn new(
        tx: mpsc::Sender<Result<Bytes, std::io::Error>>,
        source_backend: &str,
        now: time::OffsetDateTime,
    ) -> Self {
        Self {
            tx,
            source_backend: source_backend.to_string(),
            now,
            rows: 0,
        }
    }

    async fn send(&self, bytes: Bytes) -> StoreResult<()> {
        self.tx
            .send(Ok(bytes))
            .await
            .map_err(|_| ArchiveFault::Invalid("the export's reader went away".into()).into())
    }

    /// The closing line, after every row.
    pub async fn finish(self) -> StoreResult<()> {
        self.send(encode(&Line::End { rows: self.rows })).await
    }

    /// Ends the stream with an error, so the reader sees a broken archive, not a short one.
    pub async fn fail(self, e: impl std::fmt::Display) {
        let _ = self
            .tx
            .send(Err(std::io::Error::other(format!("export failed: {e}"))))
            .await;
    }
}

#[async_trait]
impl ArchiveSink for ChannelSink {
    async fn begin(&mut self, snapshot: &ArchiveSnapshot) -> StoreResult<()> {
        let manifest = Manifest::new(snapshot, &self.source_backend, self.now);
        self.send(encode(&Line::Manifest(manifest))).await
    }

    async fn row(&mut self, table: &'static str, row: ArchiveRow) -> StoreResult<()> {
        self.rows += 1;
        self.send(encode(&Line::Row {
            table: table.to_string(),
            row,
        }))
        .await
    }
}

/// Splits a byte stream into lines without holding more than one line (plus a chunk).
pub struct LineReader<S> {
    stream: S,
    buf: Vec<u8>,
    done: bool,
}

impl<S, E> LineReader<S>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin + Send,
    E: std::fmt::Display,
{
    pub fn new(stream: S) -> Self {
        Self {
            stream,
            buf: Vec::new(),
            done: false,
        }
    }

    /// The next non-empty line, or `None` at the end of input.
    pub async fn next_line(&mut self) -> Result<Option<Vec<u8>>, ArchiveFault> {
        loop {
            if let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
                let mut line: Vec<u8> = self.buf.drain(..=pos).collect();
                line.pop();
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                return Ok(Some(line));
            }
            if self.buf.len() > MAX_LINE {
                return Err(ArchiveFault::Invalid(format!(
                    "a line is longer than {MAX_LINE} bytes"
                )));
            }
            if self.done {
                if self.buf.iter().all(u8::is_ascii_whitespace) {
                    return Ok(None);
                }
                return Ok(Some(std::mem::take(&mut self.buf)));
            }
            match self.stream.next().await {
                Some(Ok(chunk)) => self.buf.extend_from_slice(&chunk),
                Some(Err(e)) => {
                    return Err(ArchiveFault::Invalid(format!(
                        "reading the archive failed: {e}"
                    )));
                }
                None => self.done = true,
            }
        }
    }

    pub async fn next(&mut self) -> Result<Option<Line>, ArchiveFault> {
        match self.next_line().await? {
            None => Ok(None),
            Some(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| ArchiveFault::Invalid(format!("a malformed line: {e}"))),
        }
    }

    /// Reads the manifest, which must be the first line.
    pub async fn manifest(&mut self) -> Result<Manifest, ArchiveFault> {
        match self.next().await? {
            Some(Line::Manifest(m)) => Ok(m),
            Some(_) => Err(ArchiveFault::Invalid(
                "the first line is not a manifest".into(),
            )),
            None => Err(ArchiveFault::Invalid("the archive is empty".into())),
        }
    }
}

/// The import side: yields the rows after the manifest, counting them, and checks the
/// `end` line and the manifest's counts before reporting the end.
pub struct ArchiveReader<S> {
    lines: LineReader<S>,
    manifest: Manifest,
    seen: BTreeMap<String, u64>,
    total: u64,
    ended: bool,
}

impl<S, E> ArchiveReader<S>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin + Send,
    E: std::fmt::Display,
{
    pub fn new(lines: LineReader<S>, manifest: Manifest) -> Self {
        Self {
            lines,
            manifest,
            seen: BTreeMap::new(),
            total: 0,
            ended: false,
        }
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn check_counts(&self, rows: u64) -> Result<(), ArchiveFault> {
        if rows != self.total {
            return Err(ArchiveFault::Invalid(format!(
                "the end line says {rows} rows but {} arrived",
                self.total
            )));
        }
        for (table, want) in &self.manifest.counts {
            let got = self.seen.get(table).copied().unwrap_or(0);
            if got != *want {
                return Err(ArchiveFault::Invalid(format!(
                    "{table}: the manifest counts {want} rows but {got} arrived"
                )));
            }
        }
        if let Some(extra) = self
            .seen
            .keys()
            .find(|t| !self.manifest.counts.contains_key(*t))
        {
            return Err(ArchiveFault::Invalid(format!(
                "{extra}: rows the manifest does not count"
            )));
        }
        Ok(())
    }
}

#[async_trait]
impl<S, E> ArchiveSource for ArchiveReader<S>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin + Send,
    E: std::fmt::Display + Send,
{
    async fn next_row(&mut self) -> StoreResult<Option<(String, ArchiveRow)>> {
        if self.ended {
            return Ok(None);
        }
        match self.lines.next().await? {
            Some(Line::Row { table, row }) => {
                *self.seen.entry(table.clone()).or_default() += 1;
                self.total += 1;
                Ok(Some((table, row)))
            }
            Some(Line::End { rows }) => {
                self.check_counts(rows)?;
                if self.lines.next_line().await?.is_some() {
                    return Err(ArchiveFault::Invalid("data after the end line".into()).into());
                }
                self.ended = true;
                Ok(None)
            }
            Some(Line::Manifest(_)) => {
                Err(ArchiveFault::Invalid("a second manifest".into()).into())
            }
            None => Err(ArchiveFault::Invalid(
                "the archive is truncated: it has no end line".into(),
            )
            .into()),
        }
    }
}
