//! Rebase and concat stay O(n log n): two edits of 100 000 rows each, on the same rows.
//!
//! The bound is the requirement's two seconds in release builds (`just test` runs this file with
//! `--release`); a debug build gets ten times as long.

#![allow(clippy::unwrap_used, clippy::cast_possible_wrap, clippy::cast_possible_truncation)]

use std::time::{Duration, Instant};

use geopkg::{Builder, Changeset, concat, rebase};

const ROWS: usize = 100_000;

fn edit(column: usize, text: &str) -> Vec<u8> {
    let mut b = Builder::changeset();
    b.table("pts", 3, &[0]).unwrap();
    for id in 0..ROWS as i64 {
        let mut old = [Some(id.into()), None, None];
        let mut new = [None, None, None];
        old[column] = Some("base".into());
        new[column] = Some(text.into());
        b.update(&old, &new).unwrap();
    }
    b.finish()
}

#[test]
fn rebase_and_concat_of_100000_changes() {
    let limit = if cfg!(debug_assertions) { Duration::from_secs(20) } else { Duration::from_secs(2) };
    // Half the rows conflict on column 1, every row also changes column 2 on our side.
    let theirs = edit(1, "theirs");
    let ours = edit(2, "ours");
    let same = edit(1, "ours");
    let (theirs, ours, same) = (
        Changeset::parse(&theirs).unwrap(),
        Changeset::parse(&ours).unwrap(),
        Changeset::parse(&same).unwrap(),
    );

    let start = Instant::now();
    let r = rebase(&theirs, &ours).unwrap();
    assert_eq!(r.conflicts(), []);
    assert_eq!(Changeset::parse(&r.finish().unwrap()).unwrap().len(), ROWS);
    let r = rebase(&theirs, &same).unwrap();
    assert_eq!(r.conflicts().len(), ROWS);
    drop(r.finish().unwrap());
    let elapsed = start.elapsed();
    assert!(elapsed < limit, "rebase took {elapsed:?}");

    let start = Instant::now();
    let both = concat(&[ours, same]).unwrap();
    assert_eq!(Changeset::parse(&both).unwrap().len(), ROWS);
    let elapsed = start.elapsed();
    assert!(elapsed < limit, "concat took {elapsed:?}");
}
