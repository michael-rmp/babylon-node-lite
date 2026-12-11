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

//! Lite validator: what a RocksDB secondary shows when the primary flushes a single column family
//! right after writes which the secondary has not read yet.
//!
//! Observed on mainnet in December 2026 (the node's `substates` flushed alone), and pinned down
//! here: the secondary shows the newest writes in the other column families, but the flushed one
//! at its state before those writes - however often it catches up - until the primary writes
//! again. (The catch-up skips the flushed writes, whose data is in the new SST file, but keeps its
//! older memtable, which hides that file.)
//!
//! The lite validator's consistency gate detects this and waits for the primary's next commit
//! (see `StateManager::lite_move_view()`). Should this test fail after a RocksDB update, the
//! behaviour has changed: review that function and its documentation.
//!
//! Details: cargo test -p node-common --test secondary_single_cf_flush -- --nocapture

use rocksdb::{Options, WriteBatch, DB};
use std::path::Path;

const SUBSTATES: &str = "substates";
const PROOFS: &str = "proofs";

struct Primary {
    db: DB,
}

impl Primary {
    fn open(path: &Path, disable_auto_compactions: bool) -> Self {
        let mut opts = Options::default();
        opts.create_if_missing(true);
        opts.create_missing_column_families(true);
        let mut cf_opts = Options::default();
        cf_opts.set_disable_auto_compactions(disable_auto_compactions);
        let cfs = [SUBSTATES, PROOFS]
            .iter()
            .map(|name| rocksdb::ColumnFamilyDescriptor::new(*name, cf_opts.clone()));
        Self {
            db: DB::open_cf_descriptors(&opts, path, cfs).unwrap(),
        }
    }

    /// One "commit": both column families in one atomic write batch, like the node's commit.
    fn commit(&self, round: u64) {
        let mut batch = WriteBatch::default();
        batch.put_cf(
            self.db.cf_handle(SUBSTATES).unwrap(),
            b"consensus_manager",
            round.to_be_bytes(),
        );
        batch.put_cf(
            self.db.cf_handle(PROOFS).unwrap(),
            b"latest",
            round.to_be_bytes(),
        );
        self.db.write(batch).unwrap();
    }

    fn flush_substates(&self) {
        self.db
            .flush_cf(self.db.cf_handle(SUBSTATES).unwrap())
            .unwrap();
    }

    fn l0_files(&self, cf: &str) -> String {
        self.db
            .property_value_cf(
                self.db.cf_handle(cf).unwrap(),
                "rocksdb.num-files-at-level0",
            )
            .unwrap()
            .unwrap_or_default()
    }
}

fn open_secondary(primary: &Path, secondary: &Path) -> DB {
    DB::open_cf_as_secondary(&Options::default(), primary, secondary, [SUBSTATES, PROOFS]).unwrap()
}

fn view(secondary: &DB) -> (u64, u64) {
    let read = |cf: &str, key: &[u8]| {
        let bytes = secondary
            .get_cf(secondary.cf_handle(cf).unwrap(), key)
            .unwrap()
            .expect("key present");
        u64::from_be_bytes(bytes.as_slice().try_into().unwrap())
    };
    (
        read(SUBSTATES, b"consensus_manager"),
        read(PROOFS, b"latest"),
    )
}

fn report(label: &str, secondary: &DB) -> bool {
    secondary.try_catch_up_with_primary().unwrap();
    let (substates, proofs) = view(secondary);
    let consistent = substates == proofs;
    eprintln!(
        "  {label}: substates round {substates}, proofs round {proofs} -> {}",
        if consistent {
            "consistent"
        } else {
            "INCONSISTENT"
        }
    );
    consistent
}

/// The mainnet sequence: the secondary has read up to round 5; the primary commits 6..8, flushes
/// `substates` alone, and only then does the secondary catch up.
fn scenario(
    name: &str,
    earlier_substates_flush: bool,
    disable_auto_compactions: bool,
) -> Vec<bool> {
    eprintln!("\n== {name} ==");
    let dir = tempfile::tempdir().unwrap();
    let primary_path = dir.path().join("primary");
    let primary = Primary::open(&primary_path, disable_auto_compactions);
    for round in 1..=3 {
        primary.commit(round);
    }
    if earlier_substates_flush {
        primary.flush_substates();
    }
    primary.commit(4);
    primary.commit(5);

    let secondary = open_secondary(&primary_path, &dir.path().join("secondary"));
    let mut results = vec![report("after opening (round 5)", &secondary)];

    for round in 6..=8 {
        primary.commit(round);
    }
    primary.flush_substates();
    eprintln!(
        "  primary flushed substates alone; L0 files: substates {}, proofs {}",
        primary.l0_files(SUBSTATES),
        primary.l0_files(PROOFS)
    );
    results.push(report("catch-up after the flush", &secondary));
    results.push(report("catch-up again, no new commit", &secondary));
    results.push(report("and once more", &secondary));

    primary.commit(9);
    results.push(report(
        "catch-up after the next commit (round 9)",
        &secondary,
    ));
    results
}

/// Control: the secondary reads rounds 6..8 from the WAL before the flush.
fn control() -> Vec<bool> {
    eprintln!("\n== control: secondary reads 6..8 before the flush ==");
    let dir = tempfile::tempdir().unwrap();
    let primary_path = dir.path().join("primary");
    let primary = Primary::open(&primary_path, true);
    for round in 1..=5 {
        primary.commit(round);
    }
    let secondary = open_secondary(&primary_path, &dir.path().join("secondary"));
    let mut results = vec![report("after opening (round 5)", &secondary)];
    for round in 6..=8 {
        primary.commit(round);
    }
    results.push(report("catch-up before the flush", &secondary));
    primary.flush_substates();
    results.push(report("catch-up after the flush", &secondary));
    primary.commit(9);
    results.push(report(
        "catch-up after the next commit (round 9)",
        &secondary,
    ));
    results
}

/// Opening, after the flush, twice more without a new write, after the next write:
const STALE_UNTIL_THE_NEXT_WRITE: [bool; 5] = [true, false, false, false, true];

#[test]
fn a_single_column_family_flush_leaves_the_secondary_stale_until_the_next_write() {
    assert_eq!(
        scenario("substates L0 empty before the flush", false, true),
        STALE_UNTIL_THE_NEXT_WRITE
    );
    assert_eq!(
        scenario("an older substates L0 file exists", true, true),
        STALE_UNTIL_THE_NEXT_WRITE
    );
    assert_eq!(
        scenario("auto compactions on", false, false),
        STALE_UNTIL_THE_NEXT_WRITE
    );
}

#[test]
fn a_secondary_which_read_the_writes_before_the_flush_stays_consistent() {
    assert_eq!(control(), [true, true, true, true]);
}
