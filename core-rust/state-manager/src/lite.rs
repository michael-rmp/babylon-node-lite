/* Copyright 2021 Radix Publishing Ltd incorporated in Jersey (Channel Islands).
 *
 * Licensed under the Radix License, Version 1.0 (the "License"); you may not use this
 * file except in compliance with the License. You may obtain a copy of the License at:
 *
 * radixfoundation.org/licenses/LICENSE-v1
 *
 * The Licensor hereby grants permission for the Canonical version of the Work to be
 * published, distributed and used under or by reference to the Licensor’s trademark
 * Radix ® and use of any unregistered trade names, logos or get-up.
 *
 * The Licensor provides the Work (and each Contributor provides its Contributions) on an
 * "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied,
 * including, without limitation, any warranties or conditions of TITLE, NON-INFRINGEMENT,
 * MERCHANTABILITY, or FITNESS FOR A PARTICULAR PURPOSE.
 *
 * Whilst the Work is capable of being deployed, used and adopted (instantiated) to create
 * a distributed ledger it is your responsibility to test and validate the code, together
 * with all logic and performance of that code under all foreseeable scenarios.
 *
 * The Licensor does not make or purport to make and hereby excludes liability for all
 * and any representation, warranty or undertaking in any form whatsoever, whether express
 * or implied, to any entity or person, including any representation, warranty or
 * undertaking, as to the functionality security use, value or other characteristics of
 * any distributed ledger nor in respect the functioning or value of any tokens which may
 * be created stored or transferred using the Work. The Licensor does not warrant that the
 * Work or any use of the Work complies with any law or regulation in any territory where
 * it may be implemented or used or that it will be appropriate for any specific purpose.
 *
 * Neither the licensor nor any current or former employees, officers, directors, partners,
 * trustees, representatives, agents, advisors, contractors, or volunteers of the Licensor
 * shall be liable for any direct or indirect, special, incidental, consequential or other
 * losses of any kind, in tort, contract or otherwise (including but not limited to loss
 * of revenue, income or profits, or loss of use or data, or loss of reputation, or loss
 * of any economic or other opportunity of whatsoever nature or howsoever arising), arising
 * out of or in connection with (without limitation of any use, misuse, of any ledger system
 * or use made or its functionality or any performance or operation of any code or protocol
 * caused by bugs or programming or logic errors or otherwise);
 *
 * A. any offer, purchase, holding, use, sale, exchange or transmission of any
 * cryptographic keys, tokens or assets created, exchanged, stored or arising from any
 * interaction with the Work;
 *
 * B. any failure in a transmission or loss of any token or assets keys or other digital
 * artefacts due to errors in transmission;
 *
 * C. bugs, hacks, logic errors or faults in the Work or any communication;
 *
 * D. system software or apparatus including but not limited to losses caused by errors
 * in holding or transmitting tokens by any third-party;
 *
 * E. breaches or failure of security including hacker attacks, loss or disclosure of
 * password, loss of private key, unauthorised use or misuse of such passwords or keys;
 *
 * F. any losses including loss of anticipated savings or other benefits resulting from
 * use of the Work or any changes to the Work (however implemented).
 *
 * You are solely responsible for; testing, validating and evaluation of all operation
 * logic, functionality, security and appropriateness of using the Work for any commercial
 * or non-commercial purpose and for any reproduction or redistribution by You of the
 * Work. You assume all risks associated with Your use of the Work and the exercise of
 * permissions under this License.
 */

//! Lite validator: following the state database of another, running node (the "primary").
//!
//! A lite validator opens the primary's database as a RocksDB secondary instance (see
//! [`StateManager::new_lite()`]) and never writes to it. Its view of the ledger changes only inside
//! [`StateManager::lite_catch_up()`].

use crate::prelude::*;
use crate::store::wal_links::PrimaryFingerprint;
use node_common::metrics::*;
use prometheus::{Histogram, IntCounter, IntGauge};
use std::path::Path;
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// Start checks of a lite validator (the layer of database protection which is in our own code).
///
/// Refuses to continue if:
/// - `primary_path` does not hold a database,
/// - this process could write to `primary_path` or to any file in it (the directory must be
///   mounted read-only or be owned by another user without write permission for us),
/// - `own_path` is inside `primary_path` or the other way round.
///
/// Nothing is created or modified at `primary_path`. `own_path` is created if missing.
/// Returns the number of checked entries of `primary_path`.
pub fn lite_start_checks(primary_path: &Path, own_path: &Path) -> Result<u64, String> {
    if !primary_path.join("CURRENT").is_file() {
        return Err(format!(
            "{} does not contain a RocksDB database (no CURRENT file)",
            primary_path.display()
        ));
    }
    if is_writable(primary_path) {
        return Err(format!(
            "the primary's database directory {} is writable for this process; it must be mounted \
             read-only or belong to another user",
            primary_path.display()
        ));
    }
    let mut checked = 0u64;
    let entries = std::fs::read_dir(primary_path)
        .map_err(|error| format!("cannot list {}: {}", primary_path.display(), error))?;
    for entry in entries {
        let entry =
            entry.map_err(|error| format!("cannot list {}: {}", primary_path.display(), error))?;
        if is_writable(&entry.path()) {
            return Err(format!(
                "{} in the primary's database directory is writable for this process",
                entry.path().display()
            ));
        }
        checked += 1;
    }

    std::fs::create_dir_all(own_path)
        .map_err(|error| format!("cannot create {}: {}", own_path.display(), error))?;
    let primary = primary_path
        .canonicalize()
        .map_err(|error| format!("{}: {}", primary_path.display(), error))?;
    let own = own_path
        .canonicalize()
        .map_err(|error| format!("{}: {}", own_path.display(), error))?;
    if own.starts_with(&primary) || primary.starts_with(&own) {
        return Err(format!(
            "the own directory {} and the primary's database directory {} must not contain each \
             other",
            own.display(),
            primary.display()
        ));
    }
    if !is_writable(&own) {
        return Err(format!(
            "the own directory {} is not writable",
            own.display()
        ));
    }
    Ok(checked)
}

/// Whether this process may write to the given path, considering both the permissions and a
/// read-only mount. Does not create or touch anything.
fn is_writable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return true; // cannot be checked: treat as a failed check
    };
    unsafe { libc::access(c_path.as_ptr(), libc::W_OK) == 0 }
}

/// The ledger state which a lite validator currently sees, after it was verified to be consistent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiteView {
    pub state_version: StateVersion,
    pub hashes: LedgerHashes,
    pub epoch: Epoch,
    /// Set if this state ends its epoch (i.e. the next transaction starts the given one).
    pub next_epoch: Option<Epoch>,
    pub proposer_timestamp_ms: i64,
    pub next_protocol_version: Option<ProtocolVersionName>,
}

#[derive(Debug, Clone, PartialEq, Eq, ScryptoSbor)]
pub enum LiteCatchUpError {
    /// RocksDB failed to catch up (e.g. the primary deleted a WAL file in the meantime).
    /// The previous view is still valid; the caller should retry later.
    CatchUpFailed(String),
    /// The view stayed inconsistent for the whole time allowed (see [`lite_consistent_view()`]).
    /// The caller must not use the database until a later catch-up succeeds.
    InconsistentView(String),
    /// The ledger went backwards, or shows different hashes at the same state version.
    /// This must never happen (e.g. the primary lost data after a power failure); the caller must
    /// stop.
    Diverged(String),
}

/// The consistency gate: the top state version must be the same in the proofs, the transactions and
/// the transaction identifiers, the proof's hashes must be those of the top transaction, the
/// state tree and the accumulator trees must be at the proof's state version (for a consensus proof:
/// present there, and in any case not beyond), and the consensus manager's substate must show the
/// epoch and round of the proof.
///
/// The primary writes a commit as one atomic batch, so this is expected to always hold. It is
/// checked anyway, since everything a lite validator signs is derived from this view.
pub fn lite_consistent_view(database: &ActualStateManagerDatabase) -> Result<LiteView, String> {
    let proof = database
        .get_latest_proof()
        .ok_or_else(|| "no ledger proof".to_string())?;
    let max_transaction_version = database.max_state_version();
    let (identifiers_version, identifiers) = database
        .get_top_transaction_identifiers()
        .ok_or_else(|| "no transaction identifiers".to_string())?;
    let header = proof.ledger_header;
    if header.state_version != max_transaction_version
        || header.state_version != identifiers_version
    {
        return Err(format!(
            "top state versions differ: proof={} transactions={} identifiers={}",
            header.state_version.number(),
            max_transaction_version.number(),
            identifiers_version.number()
        ));
    }
    if header.hashes != identifiers.resultant_ledger_hashes {
        return Err(format!(
            "ledger hashes of proof and identifiers differ at state version {}",
            header.state_version.number()
        ));
    }
    // The state tree must not be ahead of the proof: a root node of the next state version would
    // mean that its column family shows a commit which the proof's does not. (Only the absence is
    // checked: it cannot be wrong, whereas which versions have a root is the tree's business.)
    let next_root_key = StoredTreeNodeKey::new(
        header.state_version.number() + 1,
        NibblePath::new_even(vec![]),
    );
    if database.get_node(&next_root_key).is_some() {
        return Err(format!(
            "the state tree has a root of state version {}, the proof is at {}",
            header.state_version.number() + 1,
            header.state_version.number()
        ));
    }
    // The same for the slices of the transaction and receipt accumulator trees, which every commit
    // writes at its last state version:
    let next_version = header
        .state_version
        .next()
        .map_err(|error| format!("{error:?}"))?;
    if ReadableAccuTreeStore::<StateVersion, TransactionTreeHash>::get_tree_slice(
        database,
        &next_version,
    )
    .is_some()
        || ReadableAccuTreeStore::<StateVersion, ReceiptTreeHash>::get_tree_slice(
            database,
            &next_version,
        )
        .is_some()
    {
        return Err(format!(
            "the accumulator trees have a slice of state version {}, the proof is at {}",
            next_version.number(),
            header.state_version.number()
        ));
    }
    // The substates must be those of the proof's commit: every consensus commit ends with a round
    // update (or an epoch change), which writes the consensus manager's epoch and round, so a
    // substates column family behind or ahead of the proof's shows another epoch or round. (Seen
    // on mainnet: a view whose consensus manager was still at round 746 of the epoch which its
    // proof had already ended.) Proofs of other origins (genesis, protocol updates) do not carry
    // the consensus manager's round, so they are not checked here.
    if let LedgerProofOrigin::Consensus { .. } = proof.origin {
        // Nor may the trees be behind the proof: its commit has written a root of the state tree
        // (the round update changes the state) and a slice of each accumulator tree at its state
        // version. Preparing on top of a view without them would fail (a missing slice panics) or
        // give wrong hashes.
        let root_key =
            StoredTreeNodeKey::new(header.state_version.number(), NibblePath::new_even(vec![]));
        if database.get_node(&root_key).is_none() {
            return Err(format!(
                "the state tree has no root of the proof's state version {}",
                header.state_version.number()
            ));
        }
        if ReadableAccuTreeStore::<StateVersion, TransactionTreeHash>::get_tree_slice(
            database,
            &header.state_version,
        )
        .is_none()
            || ReadableAccuTreeStore::<StateVersion, ReceiptTreeHash>::get_tree_slice(
                database,
                &header.state_version,
            )
            .is_none()
        {
            return Err(format!(
                "the accumulator trees have no slice of the proof's state version {}",
                header.state_version.number()
            ));
        }
        let expected = match &header.next_epoch {
            Some(next_epoch) => (next_epoch.epoch, Round::zero()),
            None => (header.epoch, header.round),
        };
        let actual = database.get_epoch_and_round();
        if actual != expected {
            return Err(format!(
                "the substates show epoch {} round {}, the proof at state version {} expects epoch {} round {}",
                actual.0.number(),
                actual.1.number(),
                header.state_version.number(),
                expected.0.number(),
                expected.1.number()
            ));
        }
    }
    Ok(LiteView {
        state_version: header.state_version,
        hashes: header.hashes,
        epoch: header.epoch,
        next_epoch: header.next_epoch.map(|next_epoch| next_epoch.epoch),
        proposer_timestamp_ms: header.proposer_timestamp_ms,
        next_protocol_version: header.next_protocol_version,
    })
}

/// When the ledger has advanced by more than this between two catch-ups, the mempool is not told
/// about the individual committed transactions (the periodic re-evaluation removes them).
const LITE_MAX_TRANSACTIONS_REPORTED_TO_MEMPOOL: u64 = 10_000;

/// How long a catch-up waits for the database snapshots to be released.
const LITE_VIEW_LOCK_TIMEOUT: Duration = Duration::from_secs(10);

/// While the database view is inconsistent: the pause between two catch-ups (a catch-up itself
/// takes ~0.1 s on mainnet).
const LITE_GATE_RETRY_INTERVAL: Duration = Duration::from_millis(50);

/// While the database view is inconsistent: how often a WARN says so again.
const LITE_GATE_REPORT_INTERVAL: Duration = Duration::from_secs(10);

/// How long the consistency gate had to wait for a consistent view (see
/// [`StateManager::lite_catch_up()`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiteGateWait {
    pub duration: Duration,
    /// Including the one which led to the consistent view.
    pub catch_ups: u32,
}

/// Lite validator: what [`StateManager::lite_follow()`] remembers between its calls.
#[derive(Default)]
pub struct LiteFollowState {
    /// The view returned by the last successful catch-up.
    view: Option<LiteView>,
    /// When the last successful catch-up started, and what the primary's files looked like then.
    last_catch_up: Option<(Instant, Option<PrimaryFingerprint>)>,
    /// When the memory gauges were last updated.
    last_memory_report: Option<Instant>,
    metrics: Option<LiteFollowMetrics>,
}

/// Lite validator: how often the memory gauges are updated (see [`LiteMemoryMetrics`]).
const LITE_MEMORY_REPORT_INTERVAL: Duration = Duration::from_secs(10);

/// Lite validator: what the calls of [`StateManager::lite_follow()`] amount to. (Most calls
/// return right away; the timer around the native call cannot tell the catch-ups apart.)
struct LiteFollowMetrics {
    catch_ups: IntCounter,
    catch_up_seconds: Histogram,
    view_changes: IntCounter,
    inconsistent_prepares: IntCounter,
    inconsistent_views: IntCounter,
    inconsistent_view_seconds: Histogram,
    memory: LiteMemoryMetrics,
}

/// Lite validator diagnostics: where the native memory goes (RocksDB's own accounting, and what
/// the C allocator holds). Meant to tell live memory from fragmentation.
struct LiteMemoryMetrics {
    memtables: IntGauge,
    memtables_including_pinned: IntGauge,
    table_readers: IntGauge,
    block_cache: IntGauge,
    block_cache_pinned: IntGauge,
    live_versions: IntGauge,
    snapshots: IntGauge,
    malloc_in_use: IntGauge,
    malloc_free: IntGauge,
    malloc_mmapped: IntGauge,
}

impl LiteMemoryMetrics {
    fn new(registry: &MetricRegistry) -> Self {
        let gauge =
            |name: &str, help: &str| IntGauge::with_opts(opts(name, help)).registered_at(registry);
        Self {
            memtables: gauge(
                "lite_rocksdb_memtables_bytes",
                "Sum of rocksdb.cur-size-all-mem-tables over all column families.",
            ),
            memtables_including_pinned: gauge(
                "lite_rocksdb_memtables_including_pinned_bytes",
                "Sum of rocksdb.size-all-mem-tables (including memtables still pinned by readers).",
            ),
            table_readers: gauge(
                "lite_rocksdb_table_readers_bytes",
                "Sum of rocksdb.estimate-table-readers-mem (indexes and filters outside the cache).",
            ),
            block_cache: gauge(
                "lite_rocksdb_block_cache_bytes",
                "rocksdb.block-cache-usage (shared by all column families).",
            ),
            block_cache_pinned: gauge(
                "lite_rocksdb_block_cache_pinned_bytes",
                "rocksdb.block-cache-pinned-usage (shared by all column families).",
            ),
            live_versions: gauge(
                "lite_rocksdb_live_versions",
                "Sum of rocksdb.num-live-versions over all column families.",
            ),
            snapshots: gauge(
                "lite_rocksdb_snapshots",
                "rocksdb.num-snapshots (the largest value over all column families).",
            ),
            malloc_in_use: gauge(
                "lite_malloc_in_use_bytes",
                "glibc mallinfo2: bytes allocated and in use (uordblks + hblkhd).",
            ),
            malloc_free: gauge(
                "lite_malloc_free_bytes",
                "glibc mallinfo2: free bytes held by the allocator, not returned to the system (fordblks).",
            ),
            malloc_mmapped: gauge(
                "lite_malloc_mmapped_bytes",
                "glibc mallinfo2: bytes in separately mmapped blocks (hblkhd).",
            ),
        }
    }

    fn update(&self, database: &ActualStateManagerDatabase) {
        let sum = |property: &str| database.sum_int_property_over_column_families(property) as i64;
        let max = |property: &str| database.max_int_property_over_column_families(property) as i64;
        self.memtables.set(sum("rocksdb.cur-size-all-mem-tables"));
        self.memtables_including_pinned
            .set(sum("rocksdb.size-all-mem-tables"));
        self.table_readers
            .set(sum("rocksdb.estimate-table-readers-mem"));
        self.block_cache.set(max("rocksdb.block-cache-usage"));
        self.block_cache_pinned
            .set(max("rocksdb.block-cache-pinned-usage"));
        self.live_versions.set(sum("rocksdb.num-live-versions"));
        self.snapshots.set(max("rocksdb.num-snapshots"));
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        {
            // SAFETY: mallinfo2() has no preconditions; it only reads the allocator's statistics.
            let info = unsafe { libc::mallinfo2() };
            self.malloc_in_use.set((info.uordblks + info.hblkhd) as i64);
            self.malloc_free.set(info.fordblks as i64);
            self.malloc_mmapped.set(info.hblkhd as i64);
        }
    }
}

impl LiteFollowState {
    pub fn new(registry: &MetricRegistry) -> Self {
        Self {
            metrics: Some(LiteFollowMetrics {
                catch_ups: IntCounter::with_opts(opts(
                    "lite_catch_ups_total",
                    "Count of catch-ups with the primary's database (failed ones included).",
                ))
                .registered_at(registry),
                catch_up_seconds: new_histogram(
                    opts(
                        "lite_catch_up_seconds",
                        "Duration of a catch-up with the primary's database, including the wait \
                         for database snapshots to be released.",
                    ),
                    vec![
                        0.001, 0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.15, 0.25, 0.5, 1.0, 5.0,
                    ],
                )
                .registered_at(registry),
                view_changes: IntCounter::with_opts(opts(
                    "lite_view_changes_total",
                    "Count of catch-ups which found a new top of the ledger.",
                ))
                .registered_at(registry),
                inconsistent_prepares: IntCounter::with_opts(opts(
                    "lite_inconsistent_prepares_total",
                    "Count of prepares withheld because the database view did not lead to the \
                     states named in the request (see StateManager::lite_prepare()).",
                ))
                .registered_at(registry),
                inconsistent_views: IntCounter::with_opts(opts(
                    "lite_inconsistent_views_total",
                    "Count of catch-ups whose database view was inconsistent at first (the \
                     consistency gate then waited for a consistent one, or gave up).",
                ))
                .registered_at(registry),
                inconsistent_view_seconds: new_histogram(
                    opts(
                        "lite_inconsistent_view_seconds",
                        "How long the consistency gate waited for a consistent database view.",
                    ),
                    vec![0.1, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 20.0, 30.0, 60.0, 120.0],
                )
                .registered_at(registry),
                memory: LiteMemoryMetrics::new(registry),
            }),
            ..Self::default()
        }
    }
}

/// Lite validator: returns the free memory of the C allocator to the system (`malloc_trim(0)`).
///
/// A lite validator frees much more than it keeps (it re-reads the primary's WAL into memtables
/// and drops them on every flush of the primary), and glibc holds on to free memory inside its
/// arenas. Returns whether any memory was released. Does nothing on other platforms.
pub fn lite_trim_memory() -> bool {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: malloc_trim() has no preconditions; it only releases unused allocator memory.
        unsafe { libc::malloc_trim(0) == 1 }
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        false
    }
}

impl StateManager {
    /// Lite validator: prepares a vertex like [`Preparator::prepare()`], but returns a state
    /// mismatch (see [`Preparator::prepare_checked()`]) instead of panicking.
    ///
    /// A regular node's own database cannot disagree with what the node has prepared itself. A lite
    /// validator's view comes from another node's files, and on 2026-11-29 (mainnet) the ancestor
    /// transactions of a vertex once led to a different state than when this node had prepared
    /// them (same transaction root, different state and receipt roots; the primary committed the
    /// state of the first preparation). The view, or what was executed on it, could not be trusted
    /// at that moment. On a mismatch, this therefore drops the execution cache (whose stages may
    /// stem from that view) and makes the next catch-up run without postponement; the caller
    /// withholds the vertex, which is always safe.
    ///
    /// The same rules as for [`Self::lite_catch_up()`] apply to the caller.
    pub fn lite_prepare(
        &self,
        state: &mut LiteFollowState,
        prepare_request: PrepareRequest,
    ) -> Result<PrepareResult, String> {
        let result = self.preparator.prepare_checked(prepare_request);
        if let Err(mismatch) = &result {
            warn!(
                "Lite validator: a prepare was withheld, the database view did not match: {}",
                mismatch
            );
            self.execution_cache_manager.clear();
            state.last_catch_up = None;
            if let Some(metrics) = &state.metrics {
                metrics.inconsistent_prepares.inc();
            }
        }
        result
    }

    /// Lite validator: catches up with the primary (see [`Self::lite_catch_up()`]) - unless that
    /// can wait - and returns the top state version of the current view.
    ///
    /// A catch-up is expensive even when the primary has written nothing (see
    /// [`PrimaryChangeProbe`](crate::store::wal_links::PrimaryChangeProbe)). So this can be called
    /// often: it catches up when the primary's files have visibly changed, and otherwise only
    /// once `max_postponement` has passed since the last catch-up. (That limit also covers a
    /// change which the cheap check cannot see yet, and a lite validator without WAL links, which
    /// has no cheap check at all.)
    ///
    /// The primary's files change with more than commits (a validator also persists its vertex
    /// store with every consensus event), so on a busy primary they nearly always look changed.
    /// To bound the time spent catching up, no catch-up starts earlier than `min_interval` after
    /// the previous one.
    ///
    /// The same rules as for [`Self::lite_catch_up()`] apply to the caller.
    pub fn lite_follow(
        &self,
        state: &mut LiteFollowState,
        gate_max_wait: Duration,
        min_interval: Duration,
        max_postponement: Duration,
    ) -> Result<StateVersion, LiteCatchUpError> {
        // Taken before the catch-up: what the primary writes during it must count as a change.
        let started_at = Instant::now();
        let fingerprint = self
            .lite_primary_change_probe
            .as_ref()
            .and_then(|probe| probe.fingerprint());
        if let (Some(view), Some((last_started_at, last_fingerprint))) =
            (&state.view, &state.last_catch_up)
        {
            let visibly_changed = fingerprint.is_some() && fingerprint != *last_fingerprint;
            let since_last = last_started_at.elapsed();
            if since_last < min_interval || (!visibly_changed && since_last < max_postponement) {
                return Ok(view.state_version);
            }
        }
        let result = self.lite_catch_up_measured(state.view.as_ref(), gate_max_wait);
        if let Some(metrics) = &state.metrics {
            metrics.catch_ups.inc();
            metrics
                .catch_up_seconds
                .observe(started_at.elapsed().as_secs_f64());
            match &result {
                Ok((view, gate_wait)) => {
                    if state.view.as_ref().map(|previous| previous.hashes) != Some(view.hashes) {
                        metrics.view_changes.inc();
                    }
                    if let Some(gate_wait) = gate_wait {
                        metrics.inconsistent_views.inc();
                        metrics
                            .inconsistent_view_seconds
                            .observe(gate_wait.duration.as_secs_f64());
                    }
                }
                Err(LiteCatchUpError::InconsistentView(_)) => {
                    metrics.inconsistent_views.inc();
                    metrics
                        .inconsistent_view_seconds
                        .observe(gate_max_wait.as_secs_f64());
                }
                Err(_) => {}
            }
        }
        let (view, _) = result?;
        let state_version = view.state_version;
        state.view = Some(view);
        state.last_catch_up = Some((started_at, fingerprint));
        if let Some(metrics) = &state.metrics {
            let due = state
                .last_memory_report
                .is_none_or(|last| last.elapsed() >= LITE_MEMORY_REPORT_INTERVAL);
            if due {
                metrics.memory.update(self.database.access_direct().deref());
                state.last_memory_report = Some(Instant::now());
            }
        }
        Ok(state_version)
    }

    /// Lite validator: catches up with the primary and returns the verified new view.
    ///
    /// The view moves under the exclusive view lock: this waits for all database snapshots to be
    /// released, and no new snapshot can be created meanwhile. Afterwards, the in-memory services
    /// are brought in line with the new view. The caller must make sure that no `prepare` runs
    /// concurrently (in Java, both happen under the ledger lock) and that calls are not
    /// concurrent.
    ///
    /// The given `previous` is the view returned by the last successful call (if any); it is used
    /// to detect a ledger that went backwards.
    ///
    /// Should the view be inconsistent, this waits for at most `gate_max_wait` (see
    /// [`Self::lite_move_view()`]).
    pub fn lite_catch_up(
        &self,
        previous: Option<&LiteView>,
        gate_max_wait: Duration,
    ) -> Result<LiteView, LiteCatchUpError> {
        self.lite_catch_up_measured(previous, gate_max_wait)
            .map(|(view, _)| view)
    }

    /// Like [`Self::lite_catch_up()`], and tells whether (and how long) the gate had to wait.
    fn lite_catch_up_measured(
        &self,
        previous: Option<&LiteView>,
        gate_max_wait: Duration,
    ) -> Result<(LiteView, Option<LiteGateWait>), LiteCatchUpError> {
        let database = self.database.access_direct();
        let (view, gate_wait) = {
            let Some(_view_guard) = database.lock_view_for_catch_up(LITE_VIEW_LOCK_TIMEOUT) else {
                return Err(LiteCatchUpError::CatchUpFailed(format!(
                    "database snapshots were not released within {:?}",
                    LITE_VIEW_LOCK_TIMEOUT
                )));
            };
            Self::lite_move_view(database.deref(), previous, gate_max_wait)?
        };
        if previous.map(|previous| previous.hashes) != Some(view.hashes) {
            self.lite_handle_new_view(database.deref(), previous, &view);
        }
        Ok((view, gate_wait))
    }

    /// Catches up and verifies the result. To be called under the exclusive view lock.
    ///
    /// An inconsistent view is not used: this catches up again (every [`LITE_GATE_RETRY_INTERVAL`])
    /// until the view is consistent, for at most `gate_max_wait`. Meanwhile the view lock keeps
    /// every reader out, so nothing is prepared or voted on.
    ///
    /// The known cause (mainnet, December 2026; reproduced with RocksDB 10.4.2): the primary flushes
    /// a single column family (e.g. `substates`) right after commits which this secondary has not
    /// read yet. The catch-up then skips those commits for the flushed column family (their data
    /// is in the new SST file), but keeps its older memtable, which hides the SST file. Further
    /// catch-ups do not change that; the primary's next commit (in its new WAL file) does. So the
    /// wait normally lasts until the primary's next commit, and only a long stall of the network
    /// makes it run out.
    fn lite_move_view(
        database: &ActualStateManagerDatabase,
        previous: Option<&LiteView>,
        gate_max_wait: Duration,
    ) -> Result<(LiteView, Option<LiteGateWait>), LiteCatchUpError> {
        let mut first_failure: Option<Instant> = None;
        let mut last_report = Instant::now();
        let mut catch_ups: u32 = 0;
        loop {
            catch_ups += 1;
            database
                .catch_up_with_primary()
                .map_err(|error| LiteCatchUpError::CatchUpFailed(error.to_string()))?;
            match lite_consistent_view(database) {
                Ok(view) => {
                    let gate_wait = first_failure.map(|since| LiteGateWait {
                        duration: since.elapsed(),
                        catch_ups,
                    });
                    if let Some(gate_wait) = &gate_wait {
                        info!(
                            "Lite validator: the database view is consistent again after {:?} \
                             ({} catch-ups)",
                            gate_wait.duration, gate_wait.catch_ups
                        );
                    }
                    if let Some(previous) = previous {
                        if view.state_version < previous.state_version {
                            return Err(LiteCatchUpError::Diverged(format!(
                                "state version went from {} back to {}",
                                previous.state_version.number(),
                                view.state_version.number()
                            )));
                        }
                        if view.state_version == previous.state_version
                            && view.hashes != previous.hashes
                        {
                            return Err(LiteCatchUpError::Diverged(format!(
                                "different ledger hashes at the same state version {}",
                                view.state_version.number()
                            )));
                        }
                    }
                    return Ok((view, gate_wait));
                }
                Err(reason) => {
                    let since = match first_failure {
                        None => {
                            warn!(
                                "Lite validator: the database view is not consistent: {}; not \
                                 using it, catching up again until it is (at most {:?})",
                                reason, gate_max_wait
                            );
                            let now = Instant::now();
                            first_failure = Some(now);
                            last_report = now;
                            now
                        }
                        Some(since) => since,
                    };
                    let waited = since.elapsed();
                    if waited >= gate_max_wait {
                        return Err(LiteCatchUpError::InconsistentView(format!(
                            "{} (still after {:?} and {} catch-ups)",
                            reason, waited, catch_ups
                        )));
                    }
                    if last_report.elapsed() >= LITE_GATE_REPORT_INTERVAL {
                        warn!(
                            "Lite validator: the database view is still inconsistent after {:?} \
                             ({} catch-ups): {}",
                            waited, catch_ups, reason
                        );
                        last_report = Instant::now();
                    }
                    std::thread::sleep(LITE_GATE_RETRY_INTERVAL.min(gate_max_wait - waited));
                }
            }
        }
    }

    /// Brings the in-memory services in line with a new database view. A regular node does all of
    /// this in its committer, as a by-product of executing the commit.
    ///
    /// This runs without the view lock (the view cannot move: catch-ups are not concurrent), so
    /// other readers of the database are not held up.
    fn lite_handle_new_view(
        &self,
        database: &ActualStateManagerDatabase,
        previous: Option<&LiteView>,
        view: &LiteView,
    ) {
        // The execution cache's base must be the database's top. What this node has already
        // executed on top of that state (while preparing vertices) stays usable.
        self.execution_cache_manager
            .rebase(&view.hashes.transaction_root);

        // The epoch which has started since the previous view, if any: either the new view ends
        // its epoch, or the catch-up went past an epoch end which no earlier view has shown.
        let started_epoch = match (previous, view.next_epoch) {
            (_, Some(next_epoch)) => Some(next_epoch),
            (Some(previous), None)
                if previous.epoch != view.epoch && previous.next_epoch != Some(view.epoch) =>
            {
                Some(view.epoch)
            }
            _ => None,
        };

        // Protocol update readiness is evaluated at epoch changes, and only pending updates can
        // change the protocol state. Deriving it from the database reads the history of the
        // readiness signals, so it is skipped whenever nothing can have changed.
        if started_epoch.is_some()
            && !self
                .protocol_manager
                .current_protocol_state()
                .pending_protocol_updates
                .is_empty()
        {
            self.protocol_manager
                .replace_protocol_state((self.lite_protocol_state_recompute)());
        }

        if let Some(previous) = previous {
            let first = previous.state_version.number() + 1;
            let last = view.state_version.number();
            let committed_intent_hashes = if last + 1 - first
                <= LITE_MAX_TRANSACTIONS_REPORTED_TO_MEMPOOL
            {
                (first..=last)
                    .filter_map(|version| {
                        database.get_committed_transaction_identifiers(StateVersion::of(version))
                    })
                    .filter_map(|identifiers| {
                        identifiers
                            .transaction_hashes
                            .as_user()
                            .map(|user_hashes| user_hashes.transaction_intent_hash)
                    })
                    .collect()
            } else {
                vec![]
            };
            self.mempool_manager
                .handle_externally_committed_transactions(started_epoch, committed_intent_hashes);
        }

        // The health status of the System API is derived from these. The per-validator round
        // counters and per-transaction figures come from executing a commit, so they are not
        // available here.
        self.ledger_metrics.update(
            view.state_version,
            vec![],
            view.proposer_timestamp_ms,
            None,
            vec![],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::rocks_db::SecondaryDatabaseOptions;
    use crate::test::*;
    use node_common::scheduler::Scheduler;

    fn test_database_options() -> SecondaryDatabaseOptions {
        SecondaryDatabaseOptions {
            max_open_files: -1,
            block_cache_bytes: 8 * 1024 * 1024,
            cache_index_and_filter_blocks: false,
            wal_links: true,
        }
    }

    fn new_lite(primary_path: &std::path::Path, secondary_path: &std::path::Path) -> StateManager {
        new_lite_with(primary_path, secondary_path, test_database_options())
    }

    fn new_lite_with(
        primary_path: &std::path::Path,
        secondary_path: &std::path::Path,
        database_options: SecondaryDatabaseOptions,
    ) -> StateManager {
        let genesis_data = JavaGenesisData::new_from(BabylonSettings::test_default(), vec![]);
        StateManager::new_lite(
            StateManagerConfig::new_for_testing(primary_path.to_str().unwrap()),
            secondary_path.to_path_buf(),
            database_options,
            None,
            Arc::new(FixedGenesisDataResolver::new(genesis_data)),
            &LockFactory::new("lite"),
            &MetricRegistry::new(),
            &Scheduler::new("lite"),
        )
        .unwrap()
    }

    /// Prepares (without committing) the next round update on top of the given node's ledger.
    fn prepare_next_round_update(state_manager: &StateManager) -> PrepareResult {
        state_manager
            .preparator
            .prepare(next_round_update_request(state_manager))
    }

    /// The request to prepare the next round update on top of the given node's ledger.
    fn next_round_update_request(state_manager: &StateManager) -> PrepareRequest {
        let database = state_manager.database.snapshot();
        let latest_proof = database.get_latest_proof().unwrap();
        let latest_epoch_proof = database.get_latest_epoch_proof().unwrap();
        let (_, top_identifiers) = database.get_top_transaction_identifiers().unwrap();
        let proposer_address = latest_epoch_proof
            .ledger_header
            .next_epoch
            .as_ref()
            .unwrap()
            .validator_set
            .first()
            .unwrap()
            .address;
        let (round, epoch) = match &latest_proof.ledger_header.next_epoch {
            Some(next_epoch) => (Round::of(1), next_epoch.epoch),
            None => (
                Round::of(latest_proof.ledger_header.round.number() + 1),
                latest_proof.ledger_header.epoch,
            ),
        };
        drop(database);
        PrepareRequest {
            committed_ledger_hashes: top_identifiers.resultant_ledger_hashes,
            ancestor_transactions: vec![],
            ancestor_ledger_hashes: top_identifiers.resultant_ledger_hashes,
            proposed_transactions: vec![],
            round_history: RoundHistory {
                is_fallback: false,
                epoch,
                round,
                gap_round_leader_addresses: vec![],
                proposer_address,
                proposer_timestamp_ms: latest_proof.ledger_header.proposer_timestamp_ms,
            },
        }
    }

    fn top_of(state_manager: &StateManager) -> LiteView {
        lite_consistent_view(state_manager.database.access_direct().deref()).unwrap()
    }

    #[test]
    fn lite_follows_primary_and_prepares_the_same_hashes() {
        let dir = tempfile::tempdir().unwrap();
        let primary_path = dir.path().join("primary");
        let secondary_path = dir.path().join("secondary");

        let primary = create_bootstrapped_state_manager(
            StateManagerConfig::new_for_testing(primary_path.to_str().unwrap()),
            BabylonSettings::test_default(),
        );
        for _ in 0..3 {
            prepare_and_commit_round_update(&primary);
        }

        let lite = new_lite(&primary_path, &secondary_path);
        let view = lite.lite_catch_up(None, Duration::ZERO).unwrap();
        assert_eq!(view, top_of(&primary));
        assert_eq!(
            prepare_next_round_update(&lite).ledger_hashes,
            prepare_next_round_update(&primary).ledger_hashes
        );

        // The primary progresses; the lite's view only changes when it catches up:
        for _ in 0..5 {
            prepare_and_commit_round_update(&primary);
        }
        assert_eq!(top_of(&lite), view);
        assert_ne!(top_of(&primary), view);

        let new_view = lite.lite_catch_up(Some(&view), Duration::ZERO).unwrap();
        assert_eq!(new_view, top_of(&primary));
        assert_eq!(
            new_view.state_version.number(),
            view.state_version.number() + 5
        );
        assert_eq!(
            prepare_next_round_update(&lite).ledger_hashes,
            prepare_next_round_update(&primary).ledger_hashes
        );

        // Catching up without progress keeps the view:
        assert_eq!(
            lite.lite_catch_up(Some(&new_view), Duration::ZERO).unwrap(),
            new_view
        );

        // The lite has prepared the next round update (above). When the primary commits exactly
        // that, the lite's execution cache is moved forward instead of being thrown away...
        prepare_and_commit_round_update(&primary);
        let committed_view = top_of(&primary);
        assert!(lite
            .execution_cache_manager
            .rebase(&committed_view.hashes.transaction_root));
        // ... while an unknown state makes it start from scratch:
        let unknown_root = TransactionTreeHash::from(Hash([9; 32]));
        assert!(!lite.execution_cache_manager.rebase(&unknown_root));
        // (The catch-up below puts the base where the database is.)
        let new_view = lite.lite_catch_up(Some(&new_view), Duration::ZERO).unwrap();
        assert_eq!(new_view, committed_view);
        assert_eq!(
            prepare_next_round_update(&lite).ledger_hashes,
            prepare_next_round_update(&primary).ledger_hashes
        );

        // Over epoch changes, the lite's protocol state is the one the primary has tracked:
        commit_round_updates_until_epoch(&primary, Epoch::of(new_view.epoch.number() + 2));
        let later_view = lite.lite_catch_up(Some(&new_view), Duration::ZERO).unwrap();
        assert_eq!(later_view, top_of(&primary));
        assert!(later_view.epoch.number() > new_view.epoch.number());
        assert_eq!(
            lite.protocol_manager.current_protocol_state(),
            primary.protocol_manager.current_protocol_state()
        );
        assert_eq!(
            prepare_next_round_update(&lite).ledger_hashes,
            prepare_next_round_update(&primary).ledger_hashes
        );
    }

    /// A request whose ancestors do not lead to the state it names (as on mainnet on 2026-11-29,
    /// when the view could not be trusted for a moment).
    fn mismatching_request(state_manager: &StateManager) -> PrepareRequest {
        let mut request = next_round_update_request(state_manager);
        request.ancestor_ledger_hashes.state_root = StateHash::from(Hash([7; 32]));
        request
    }

    #[test]
    #[should_panic(expected = "after ancestor transactions does not match the state")]
    fn a_regular_prepare_still_panics_on_a_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let primary = create_bootstrapped_state_manager(
            StateManagerConfig::new_for_testing(dir.path().join("primary").to_str().unwrap()),
            BabylonSettings::test_default(),
        );
        primary.preparator.prepare(mismatching_request(&primary));
    }

    #[test]
    fn lite_withholds_a_prepare_on_a_mismatch_and_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let primary_path = dir.path().join("primary");
        let secondary_path = dir.path().join("secondary");
        let primary = create_bootstrapped_state_manager(
            StateManagerConfig::new_for_testing(primary_path.to_str().unwrap()),
            BabylonSettings::test_default(),
        );
        for _ in 0..3 {
            prepare_and_commit_round_update(&primary);
        }
        let lite = new_lite(&primary_path, &secondary_path);
        let mut state = LiteFollowState::new(&MetricRegistry::new());
        lite.lite_follow(
            &mut state,
            Duration::ZERO,
            Duration::ZERO,
            Duration::from_secs(3600),
        )
        .unwrap();
        assert!(state.last_catch_up.is_some());

        // A mismatch is returned (not a panic), counted, and the next catch-up is due at once:
        let mismatch = lite
            .lite_prepare(&mut state, mismatching_request(&lite))
            .unwrap_err();
        assert!(
            mismatch.contains("after ancestor transactions does not match"),
            "{}",
            mismatch
        );
        assert_eq!(
            state.metrics.as_ref().unwrap().inconsistent_prepares.get(),
            1
        );
        assert!(state.last_catch_up.is_none());

        // The lite goes on as before: it follows and prepares what the primary prepares.
        prepare_and_commit_round_update(&primary);
        lite.lite_follow(
            &mut state,
            Duration::ZERO,
            Duration::ZERO,
            Duration::from_secs(3600),
        )
        .unwrap();
        assert_eq!(top_of(&lite), top_of(&primary));
        let prepared = lite
            .lite_prepare(&mut state, next_round_update_request(&lite))
            .unwrap();
        assert_eq!(
            prepared.ledger_hashes,
            prepare_next_round_update(&primary).ledger_hashes
        );
        assert_eq!(
            state.metrics.as_ref().unwrap().inconsistent_prepares.get(),
            1
        );
    }

    /// A request whose round update cannot run on the state it names: its round does not move
    /// forward (as on mainnet on 2026-12-07, when the view's consensus manager was still at a
    /// round of the previous epoch).
    fn backwards_round_request(state_manager: &StateManager) -> PrepareRequest {
        let mut request = next_round_update_request(state_manager);
        request.round_history.round = Round::of(request.round_history.round.number() - 1);
        request
    }

    #[test]
    #[should_panic(expected = "round update (ledger hash")]
    fn a_regular_prepare_still_panics_on_a_failing_round_update() {
        let dir = tempfile::tempdir().unwrap();
        let primary = create_bootstrapped_state_manager(
            StateManagerConfig::new_for_testing(dir.path().join("primary").to_str().unwrap()),
            BabylonSettings::test_default(),
        );
        prepare_and_commit_round_update(&primary);
        primary
            .preparator
            .prepare(backwards_round_request(&primary));
    }

    #[test]
    fn lite_withholds_a_prepare_whose_round_update_fails() {
        let dir = tempfile::tempdir().unwrap();
        let primary_path = dir.path().join("primary");
        let primary = create_bootstrapped_state_manager(
            StateManagerConfig::new_for_testing(primary_path.to_str().unwrap()),
            BabylonSettings::test_default(),
        );
        for _ in 0..3 {
            prepare_and_commit_round_update(&primary);
        }
        let lite = new_lite(&primary_path, &dir.path().join("secondary"));
        let mut state = LiteFollowState::new(&MetricRegistry::new());
        lite.lite_follow(
            &mut state,
            Duration::ZERO,
            Duration::ZERO,
            Duration::from_secs(3600),
        )
        .unwrap();

        let failure = lite
            .lite_prepare(&mut state, backwards_round_request(&lite))
            .unwrap_err();
        assert!(failure.contains("InvalidRoundUpdate"), "{}", failure);
        assert_eq!(
            state.metrics.as_ref().unwrap().inconsistent_prepares.get(),
            1
        );
        assert!(state.last_catch_up.is_none());

        // Nothing of the failed round update stays behind:
        let prepared = lite
            .lite_prepare(&mut state, next_round_update_request(&lite))
            .unwrap();
        assert_eq!(
            prepared.ledger_hashes,
            prepare_next_round_update(&primary).ledger_hashes
        );
    }

    /// Commits the next round update on the given node, under a proof which names another round
    /// than the one the round update has written.
    fn commit_next_round_update_under_proof_of_round(state_manager: &StateManager, round: Round) {
        let request = next_round_update_request(state_manager);
        let epoch = request.round_history.epoch;
        let prepared = state_manager.preparator.prepare(request);
        let database = state_manager.database.access_direct();
        let latest_proof = database.get_latest_proof().unwrap();
        let (top_state_version, _) = database.get_top_transaction_identifiers().unwrap();
        drop(database);
        state_manager
            .committer
            .commit(CommitRequest {
                transactions: prepared.committed.iter().map(|p| p.raw.clone()).collect(),
                proof: LedgerProof {
                    ledger_header: LedgerHeader {
                        epoch,
                        round,
                        state_version: top_state_version.next().unwrap(),
                        hashes: prepared.ledger_hashes,
                        consensus_parent_round_timestamp_ms: latest_proof
                            .ledger_header
                            .consensus_parent_round_timestamp_ms,
                        proposer_timestamp_ms: latest_proof.ledger_header.proposer_timestamp_ms,
                        next_epoch: prepared.next_epoch.clone(),
                        next_protocol_version: prepared.next_protocol_version.clone(),
                    },
                    origin: LedgerProofOrigin::Consensus {
                        opaque: Hash([0u8; 32]),
                        timestamped_signatures: vec![],
                    },
                },
                vertex_store: None,
                self_validator_id: None,
            })
            .unwrap();
    }

    #[test]
    fn the_gate_refuses_substates_which_do_not_match_the_proof() {
        let dir = tempfile::tempdir().unwrap();
        let primary_path = dir.path().join("primary");
        let primary = create_bootstrapped_state_manager(
            StateManagerConfig::new_for_testing(primary_path.to_str().unwrap()),
            // Long epochs, so that the proofs below do not change the epoch:
            BabylonSettings::test_default().with_consensus_manager_config(
                ConsensusManagerConfig::test_default().with_epoch_change_condition(
                    EpochChangeCondition {
                        min_round_count: 100,
                        max_round_count: 100,
                        target_duration_millis: 0,
                    },
                ),
            ),
        );
        for _ in 0..3 {
            prepare_and_commit_round_update(&primary);
        }
        let lite = new_lite(&primary_path, &dir.path().join("secondary"));
        // Within an epoch, a regular proof passes (its round is the consensus manager's):
        let view = lite.lite_catch_up(None, Duration::ZERO).unwrap();
        assert_eq!(view.next_epoch, None);

        // The consensus manager is at the round after the proof's, as if the substates were one
        // commit ahead of the proof:
        let proof_round = primary
            .database
            .access_direct()
            .get_latest_proof()
            .unwrap()
            .ledger_header
            .round;
        commit_next_round_update_under_proof_of_round(&primary, proof_round);
        let refusal = lite_consistent_view(primary.database.access_direct().deref()).unwrap_err();
        assert!(refusal.contains("the substates show epoch"), "{}", refusal);
        match lite.lite_catch_up(Some(&view), Duration::ZERO) {
            Err(LiteCatchUpError::InconsistentView(reason)) => {
                assert!(reason.contains("the substates show epoch"), "{}", reason)
            }
            other => panic!("expected an inconsistent view, got {:?}", other),
        }
    }

    /// A primary whose epochs are long enough for the tests below (no epoch change in between).
    fn primary_with_long_epochs(primary_path: &std::path::Path) -> StateManager {
        create_bootstrapped_state_manager(
            StateManagerConfig::new_for_testing(primary_path.to_str().unwrap()),
            BabylonSettings::test_default().with_consensus_manager_config(
                ConsensusManagerConfig::test_default().with_epoch_change_condition(
                    EpochChangeCondition {
                        min_round_count: 100,
                        max_round_count: 100,
                        target_duration_millis: 0,
                    },
                ),
            ),
        )
    }

    /// The mainnet case (December 2026): the primary commits, then flushes `substates` alone
    /// before this secondary has read those commits. The secondary then shows the newest proof,
    /// but the substates of before those commits - however often it catches up - until the
    /// primary's next commit.
    fn lite_behind_a_single_substates_flush(
        primary: &StateManager,
        lite: &StateManager,
    ) -> LiteView {
        let view = lite.lite_catch_up(None, Duration::ZERO).unwrap();
        for _ in 0..3 {
            prepare_and_commit_round_update(primary);
        }
        primary.database.access_direct().flush_only_substates();
        view
    }

    #[test]
    fn the_gate_waits_for_the_primarys_next_commit_after_a_single_column_family_flush() {
        let dir = tempfile::tempdir().unwrap();
        let primary_path = dir.path().join("primary");
        let primary = primary_with_long_epochs(&primary_path);
        for _ in 0..3 {
            prepare_and_commit_round_update(&primary);
        }
        let lite = new_lite(&primary_path, &dir.path().join("secondary"));
        let view = lite_behind_a_single_substates_flush(&primary, &lite);

        // Without waiting, the gate refuses the view (and repeating that does not help):
        for _ in 0..3 {
            match lite.lite_catch_up(Some(&view), Duration::ZERO) {
                Err(LiteCatchUpError::InconsistentView(reason)) => {
                    assert!(reason.contains("the substates show epoch"), "{}", reason)
                }
                other => panic!("expected an inconsistent view, got {:?}", other),
            }
        }

        // Waiting, the gate lets the view through once the primary has committed again:
        let delay = Duration::from_millis(300);
        let (view_after, gate_wait) = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(delay);
                prepare_and_commit_round_update(&primary);
            });
            lite.lite_catch_up_measured(Some(&view), Duration::from_secs(30))
                .unwrap()
        });
        assert_eq!(view_after, top_of(&primary));
        let gate_wait = gate_wait.expect("the gate had to wait");
        assert!(gate_wait.duration >= delay / 2, "{:?}", gate_wait);
        assert!(
            gate_wait.duration < Duration::from_secs(30),
            "{:?}",
            gate_wait
        );
        assert!(gate_wait.catch_ups > 1, "{:?}", gate_wait);

        // And the next catch-up is a regular one:
        assert_eq!(
            lite.lite_catch_up_measured(Some(&view_after), Duration::from_secs(30)),
            Ok((view_after, None))
        );
    }

    #[test]
    fn the_gate_gives_up_after_the_maximum_wait() {
        let dir = tempfile::tempdir().unwrap();
        let primary_path = dir.path().join("primary");
        let primary = primary_with_long_epochs(&primary_path);
        for _ in 0..3 {
            prepare_and_commit_round_update(&primary);
        }
        let lite = new_lite(&primary_path, &dir.path().join("secondary"));
        let view = lite_behind_a_single_substates_flush(&primary, &lite);

        let max_wait = Duration::from_millis(400);
        let started_at = Instant::now();
        match lite.lite_catch_up(Some(&view), max_wait) {
            Err(LiteCatchUpError::InconsistentView(reason)) => {
                assert!(reason.contains("the substates show epoch"), "{}", reason);
                assert!(reason.contains("catch-ups)"), "{}", reason);
            }
            other => panic!("expected an inconsistent view, got {:?}", other),
        }
        let took = started_at.elapsed();
        assert!(took >= max_wait, "{:?}", took);
        assert!(took < max_wait + Duration::from_secs(5), "{:?}", took);
    }

    #[test]
    fn lite_follow_counts_the_gate_waits() {
        let dir = tempfile::tempdir().unwrap();
        let primary_path = dir.path().join("primary");
        let primary = primary_with_long_epochs(&primary_path);
        for _ in 0..3 {
            prepare_and_commit_round_update(&primary);
        }
        let lite = new_lite(&primary_path, &dir.path().join("secondary"));
        let registry = MetricRegistry::new();
        let mut state = LiteFollowState::new(&registry);
        let always = Duration::ZERO;
        lite.lite_follow(&mut state, Duration::ZERO, always, always)
            .unwrap();
        for _ in 0..3 {
            prepare_and_commit_round_update(&primary);
        }
        primary.database.access_direct().flush_only_substates();

        assert!(matches!(
            lite.lite_follow(&mut state, Duration::ZERO, always, always),
            Err(LiteCatchUpError::InconsistentView(_))
        ));
        let top = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(200));
                prepare_and_commit_round_update(&primary);
            });
            lite.lite_follow(&mut state, Duration::from_secs(30), always, always)
                .unwrap()
        });
        assert_eq!(top, top_of(&primary).state_version);
        let metrics = state.metrics.as_ref().unwrap();
        assert_eq!(metrics.inconsistent_views.get(), 2);
        assert_eq!(metrics.inconsistent_view_seconds.get_sample_count(), 2);
    }

    #[test]
    fn lite_postpones_a_catch_up_only_while_the_primary_looks_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let primary_path = dir.path().join("primary");
        let primary = create_bootstrapped_state_manager(
            StateManagerConfig::new_for_testing(primary_path.to_str().unwrap()),
            BabylonSettings::test_default(),
        );
        prepare_and_commit_round_update(&primary);
        let never = Duration::ZERO;
        let long = Duration::from_secs(3600);

        // With WAL links, a write of the primary is noticed right away:
        let lite = new_lite(&primary_path, &dir.path().join("with_links"));
        let mut state = LiteFollowState::default();
        let start = top_of(&primary).state_version;
        assert_eq!(
            lite.lite_follow(&mut state, Duration::ZERO, never, long),
            Ok(start)
        );
        assert_eq!(
            lite.lite_follow(&mut state, Duration::ZERO, never, long),
            Ok(start)
        );
        let unchanged_since = state.last_catch_up.clone().unwrap().0;
        prepare_and_commit_round_update(&primary);
        let next = top_of(&primary).state_version;
        assert_ne!(next, start);
        assert_eq!(
            lite.lite_follow(&mut state, Duration::ZERO, never, long),
            Ok(next)
        );
        assert_eq!(top_of(&lite).state_version, next);
        // ... and nothing was caught up in between:
        assert!(state.last_catch_up.clone().unwrap().0 > unchanged_since);
        let caught_up_at = state.last_catch_up.clone().unwrap().0;
        assert_eq!(
            lite.lite_follow(&mut state, Duration::ZERO, never, long),
            Ok(next)
        );
        assert_eq!(state.last_catch_up.clone().unwrap().0, caught_up_at);
        // Too soon after the last catch-up, even a visible change has to wait:
        prepare_and_commit_round_update(&primary);
        assert_eq!(
            lite.lite_follow(&mut state, Duration::ZERO, long, long),
            Ok(next)
        );
        let next = top_of(&primary).state_version;
        assert_eq!(
            lite.lite_follow(&mut state, Duration::ZERO, never, long),
            Ok(next)
        );
        let caught_up_at = state.last_catch_up.clone().unwrap().0;
        // Without postponement, every call catches up:
        assert_eq!(
            lite.lite_follow(&mut state, Duration::ZERO, never, never),
            Ok(next)
        );
        assert!(state.last_catch_up.clone().unwrap().0 > caught_up_at);

        // Without WAL links there is no cheap check, only the time limit:
        let lite = new_lite_with(
            &primary_path,
            &dir.path().join("without_links"),
            SecondaryDatabaseOptions {
                wal_links: false,
                ..test_database_options()
            },
        );
        let mut state = LiteFollowState::default();
        assert_eq!(
            lite.lite_follow(&mut state, Duration::ZERO, never, long),
            Ok(next)
        );
        prepare_and_commit_round_update(&primary);
        assert_eq!(
            lite.lite_follow(&mut state, Duration::ZERO, never, long),
            Ok(next)
        );
        assert_eq!(
            lite.lite_follow(&mut state, Duration::ZERO, never, never),
            Ok(top_of(&primary).state_version)
        );
    }

    #[test]
    fn lite_detects_a_ledger_that_went_backwards() {
        let dir = tempfile::tempdir().unwrap();
        let primary_path = dir.path().join("primary");
        let primary = create_bootstrapped_state_manager(
            StateManagerConfig::new_for_testing(primary_path.to_str().unwrap()),
            BabylonSettings::test_default(),
        );
        let lite = new_lite(&primary_path, &dir.path().join("secondary"));
        let view = lite.lite_catch_up(None, Duration::ZERO).unwrap();

        let mut ahead = view.clone();
        ahead.state_version = view.state_version.next().unwrap();
        assert!(matches!(
            lite.lite_catch_up(Some(&ahead), Duration::ZERO),
            Err(LiteCatchUpError::Diverged(_))
        ));

        let mut forked = view.clone();
        forked.hashes.state_root = StateHash::from(Hash([7; 32]));
        assert!(matches!(
            lite.lite_catch_up(Some(&forked), Duration::ZERO),
            Err(LiteCatchUpError::Diverged(_))
        ));
        drop(primary);
    }

    #[test]
    fn start_checks_refuse_a_writable_primary() {
        let dir = tempfile::tempdir().unwrap();
        let primary_path = dir.path().join("primary");
        let own_path = dir.path().join("own");
        std::fs::create_dir(&primary_path).unwrap();

        // No database:
        assert!(lite_start_checks(&primary_path, &own_path)
            .unwrap_err()
            .contains("no CURRENT file"));
        assert!(!own_path.exists());

        // A database we could write to (as in this test, owned by ourselves):
        std::fs::write(primary_path.join("CURRENT"), "x").unwrap();
        assert!(lite_start_checks(&primary_path, &own_path)
            .unwrap_err()
            .contains("is writable for this process"));
        assert!(!own_path.exists());
    }

    #[test]
    fn lite_refuses_a_missing_database() {
        let dir = tempfile::tempdir().unwrap();
        let genesis_data = JavaGenesisData::new_from(BabylonSettings::test_default(), vec![]);
        let result = StateManager::new_lite(
            StateManagerConfig::new_for_testing(dir.path().join("nothing").to_str().unwrap()),
            dir.path().join("secondary"),
            test_database_options(),
            None,
            Arc::new(FixedGenesisDataResolver::new(genesis_data)),
            &LockFactory::new("lite"),
            &MetricRegistry::new(),
            &Scheduler::new("lite"),
        );
        assert!(result.is_err());
        assert!(
            !dir.path().join("nothing").exists(),
            "must not create the primary"
        );
    }
}
