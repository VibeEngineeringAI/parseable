/*
 * Parseable Server (C) 2022 - 2025 Parseable, Inc.
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! Numbers for the Parquet files made in a staging directory, in the order in
//! which they are started. The number is the random part of the ULID in the
//! name of the file, so names look as they always did.
//!
//! The time in a ULID cannot give that order: clocks step back, also across a
//! restart. A file with too early a time would seem to be older than it is.

use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex, PoisonError},
};

use serde::{Deserialize, Serialize};
use ulid::Ulid;

/// In the staging directory, so that it is lost together with the rows there.
const STATE_FILE: &str = ".parquet-file-numbers";
const NUMBER_BITS: u32 = 40;
const MAX: u64 = (1 << NUMBER_BITS) - 1;
/// Numbers that one write of the state allows to use.
const RESERVED_AT_ONCE: u64 = 1 << 20;
/// With fewer than this left, [`keep_reserved`] reserves more.
const KEPT_RESERVED: u64 = RESERVED_AT_ONCE / 2;
/// An answer needs so many, for the files that are started after it. They get
/// their numbers even if the state cannot be written any more.
const LEFT_FOR_ANSWERS: u64 = KEPT_RESERVED / 2;

/// Only numbers of the same staging directory compare. Older versions named
/// files at random, which gives other directories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileNumber {
    pub directory: u64,
    pub number: u64,
}

impl FileNumber {
    pub fn of(id: Ulid) -> Self {
        let random = id.random();
        Self {
            directory: (random >> NUMBER_BITS) as u64 & MAX,
            number: random as u64 & MAX,
        }
    }

    pub(super) fn into_id(self) -> Ulid {
        let random = u128::from(self.directory) << NUMBER_BITS | u128::from(self.number);
        Ulid::from_parts(Ulid::new().timestamp_ms(), random)
    }
}

/// Whether queries saw the rows of a new file in this run of the process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Rows {
    /// They may be in answers that were given before the file was started.
    Answered,
    /// An earlier run left them on disk, and only that one may have answered
    /// with them. So the file comes after all of that run, and before
    /// everything that this one says about its last file.
    Recovered,
    /// No query of any run reads them before the file is published. It gets no
    /// number: nobody has its rows who does not see its name.
    Unread,
}

struct Numbers {
    last: FileNumber,
    last_recovered: u64,
    first: u64,
    reserved: u64,
}

static NUMBERS: LazyLock<Mutex<HashMap<PathBuf, Numbers>>> = LazyLock::new(Default::default);

/// Reserves more numbers if few are left, which writes to the disk. The others
/// never use the disk, so that they can be called under locks. They fail if
/// this did not succeed once.
pub(crate) fn keep_reserved(staging: &Path) -> io::Result<()> {
    let mut all = NUMBERS.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(numbers) = all.get_mut(staging) else {
        all.insert(staging.to_owned(), read(staging)?);
        return Ok(());
    };
    if numbers.left() < KEPT_RESERVED {
        numbers.reserved = reserve(staging, numbers.last.directory, numbers.reserved)?;
    }
    Ok(())
}

/// The number of the file started last in the staging directory `staging`,
/// except for files with [`Rows::Recovered`].
pub(crate) fn last(staging: &Path) -> io::Result<FileNumber> {
    with(staging, |numbers| {
        if numbers.left() < LEFT_FOR_ANSWERS {
            return Err(io::Error::other("too few file numbers are left"));
        }
        Ok(numbers.last)
    })
}

pub(super) fn next(staging: &Path, rows: Rows) -> io::Result<FileNumber> {
    with(staging, |numbers| {
        if rows == Rows::Recovered {
            if numbers.last_recovered == numbers.first {
                return Err(io::Error::other("all numbers for recovered rows are used"));
            }
            numbers.last_recovered += 1;
            return Ok(FileNumber {
                number: numbers.last_recovered,
                ..numbers.last
            });
        }
        if numbers.left() == 0 {
            return Err(io::Error::other("no file number is left"));
        }
        numbers.last.number += 1;
        Ok(numbers.last)
    })
}

impl Numbers {
    fn left(&self) -> u64 {
        self.reserved - self.last.number
    }
}

fn with<T>(staging: &Path, run: impl FnOnce(&mut Numbers) -> io::Result<T>) -> io::Result<T> {
    let mut all = NUMBERS.lock().unwrap_or_else(PoisonError::into_inner);
    match all.get_mut(staging) {
        Some(numbers) => run(numbers),
        None => Err(io::Error::other("no file numbers are reserved")),
    }
}

fn read(staging: &Path) -> io::Result<Numbers> {
    let state = match fs::read(staging.join(STATE_FILE)) {
        Ok(state) => serde_json::from_slice(&state).ok(),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    // Whatever was reserved may have been used by an earlier run.
    let used = state
        .filter(|used: &FileNumber| used.directory <= MAX && used.number <= MAX)
        .unwrap_or_else(|| FileNumber {
            number: 0,
            ..FileNumber::of(Ulid::new())
        });
    let first = used.number + RESERVED_AT_ONCE;
    let reserved = reserve(staging, used.directory, first)?;
    Ok(Numbers {
        last: FileNumber {
            number: first,
            ..used
        },
        last_recovered: used.number,
        first,
        reserved,
    })
}

/// Returns the last number that may be used from now on.
fn reserve(staging: &Path, directory: u64, used: u64) -> io::Result<u64> {
    let reserved = used + RESERVED_AT_ONCE;
    if reserved > MAX {
        return Err(io::Error::other("all file numbers are used"));
    }
    write(staging, directory, reserved)?;
    Ok(reserved)
}

fn write(staging: &Path, directory: u64, number: u64) -> io::Result<()> {
    let path = staging.join(STATE_FILE);
    let temporary = path.with_extension("tmp");
    let mut file = File::create(&temporary)?;
    file.write_all(&serde_json::to_vec(&FileNumber { directory, number })?)?;
    file.sync_all()?;
    fs::rename(&temporary, &path)?;
    super::conversion_journal::sync_directory(staging)
}

/// As after a restart of the process.
#[cfg(test)]
pub(crate) fn forget(staging: &Path) {
    NUMBERS.lock().unwrap().remove(staging);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next(staging: &Path) -> FileNumber {
        super::next(staging, Rows::Answered).unwrap()
    }

    fn restart(staging: &Path) {
        forget(staging);
        keep_reserved(staging).unwrap();
    }

    /// Conversions hold locks meanwhile, and ask once for each file.
    #[test]
    fn only_reserving_uses_the_disk() {
        let staging = tempfile::tempdir().unwrap();
        let staging = staging.path();
        for rows in [Rows::Answered, Rows::Recovered] {
            assert!(super::next(staging, rows).is_err());
        }
        assert!(last(staging).is_err());
        assert_eq!(staging.read_dir().unwrap().count(), 0);
        keep_reserved(staging).unwrap();
        assert_eq!(next(staging), last(staging).unwrap());
    }

    #[test]
    fn numbers_only_go_up_whatever_the_clock_says() {
        let staging = tempfile::tempdir().unwrap();
        let staging = staging.path();
        keep_reserved(staging).unwrap();
        let first = next(staging);
        assert_eq!(FileNumber::of(first.into_id()), first);
        assert_eq!(last(staging).unwrap(), first);
        let second = next(staging);
        assert_eq!(second.directory, first.directory);
        assert!(second.number > first.number);

        // Nothing in the state depends on the time, so a restart with another
        // clock is a restart.
        restart(staging);
        let recovered = super::next(staging, Rows::Recovered).unwrap();
        let after_restart = last(staging).unwrap();
        assert_eq!(after_restart.directory, first.directory);
        assert!(second.number < recovered.number && recovered.number < after_restart.number);
        assert!(next(staging).number > after_restart.number);

        // Without the state, nothing compares with earlier files.
        for state in [
            "{".to_owned(),
            format!(
                r#"{{"directory":{},"number":{}}}"#,
                first.directory,
                u64::MAX
            ),
            format!(
                r#"{{"directory":{},"number":1}}"#,
                first.directory | MAX + 1
            ),
        ] {
            fs::write(staging.join(STATE_FILE), state).unwrap();
            restart(staging);
            let last = last(staging).unwrap();
            assert_ne!(last.directory, first.directory);
            assert!(last.directory <= MAX && last.number <= MAX);
        }
        assert_ne!(
            FileNumber::of(Ulid::new()).directory,
            FileNumber::of(Ulid::new()).directory
        );
    }

    #[test]
    fn numbers_beyond_those_reserved_are_written_first() {
        let staging = tempfile::tempdir().unwrap();
        let staging = staging.path();
        keep_reserved(staging).unwrap();
        let first = next(staging);
        let recovered = |_| super::next(staging, Rows::Recovered);
        let before = (0..RESERVED_AT_ONCE)
            .map(recovered)
            .collect::<io::Result<Vec<_>>>();
        let before = before.unwrap();
        assert!(before.iter().all(|file| file.number < first.number));
        assert!(recovered(0).is_err());
        for _ in 0..RESERVED_AT_ONCE {
            keep_reserved(staging).unwrap();
            next(staging);
        }
        let used = last(staging).unwrap();
        assert_eq!(used.number, first.number + RESERVED_AT_ONCE);
        restart(staging);
        assert!(recovered(0).unwrap().number > used.number);
    }

    /// An answer that names the last file promises numbers for the next ones.
    #[test]
    fn a_disk_that_fails_after_an_answer_leaves_numbers_for_it() {
        let parent = tempfile::tempdir().unwrap();
        let staging = &parent.path().join("staging");
        fs::create_dir(staging).unwrap();
        keep_reserved(staging).unwrap();
        while with(staging, |numbers| Ok(numbers.left())).unwrap() > LEFT_FOR_ANSWERS {
            next(staging);
        }
        fs::remove_dir_all(staging).unwrap();
        assert!(keep_reserved(staging).is_err());
        let answered = last(staging).unwrap();
        for number in 1..=LEFT_FOR_ANSWERS {
            assert_eq!(next(staging).number, answered.number + number);
        }
        // So few are left that no other answer may be given.
        assert!(last(staging).is_err());
        assert!(super::next(staging, Rows::Answered).is_err());
    }
}
