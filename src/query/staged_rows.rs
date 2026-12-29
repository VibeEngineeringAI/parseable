/*
 * Parseable Server (C) 2022 - 2025 Parseable, Inc.
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! Rows that a querier gets from ingestors, and the files in the store that
//! it must not read as they hold the same rows.
//!
//! An ingestor takes its staged rows and [`StagedCoverage`] in one step. Every
//! row it has is then either
//! - in the answer. Any file that it is in, now or later, is covered: the file
//!   is listed, or gets a number after `last`.
//! - or in a file that was committed and removed from staging before. That file
//!   is neither, and a querier that reads the manifests afterwards finds it.

use std::{collections::HashMap, sync::Arc};

use arrow_schema::{Schema, SchemaRef};
use object_store::path::Path;
use serde::{Deserialize, Serialize};
use ulid::Ulid;

use crate::parseable::FileNumber;

/// Key in the metadata of the schema of an answer that has staged rows only.
const METADATA_KEY: &str = "parseable.staged_rows";

/// The files that hold rows an ingestor answered with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedCoverage {
    /// Names, in staging, of its Parquet files and those it is working on.
    pub files: Vec<String>,
    /// All files that the ingestor started after this one are covered too.
    pub last: FileNumber,
}

impl StagedCoverage {
    pub fn add_to(&self, schema: &Schema) -> SchemaRef {
        let mut metadata = schema.metadata.clone();
        let coverage = serde_json::to_string(self).expect("names and numbers are JSON");
        metadata.insert(METADATA_KEY.to_owned(), coverage);
        Arc::new(Schema::new_with_metadata(schema.fields.clone(), metadata))
    }

    /// `None` if the answer has uploaded rows too, as from older versions.
    pub fn of_answer(schema: &Schema) -> serde_json::Result<Option<Self>> {
        let coverage = schema.metadata.get(METADATA_KEY);
        coverage.map(|json| serde_json::from_str(json)).transpose()
    }
}

/// The name of a staged file, and how object stores spell it.
#[derive(Debug)]
struct Name {
    raw: String,
    encoded: String,
}

/// [`StagedCoverage`] of all ingestors, for looking up files.
#[derive(Debug, Default)]
pub struct CoveredFiles {
    // By the part of the name after `.data.`, which is all but unique.
    listed: HashMap<String, Vec<Name>>,
    // By staging directory.
    last: HashMap<u64, u64>,
}

impl CoveredFiles {
    pub fn new(answers: impl IntoIterator<Item = StagedCoverage>) -> Self {
        let mut covered = Self::default();
        for StagedCoverage { files, last } in answers {
            for file in files {
                if let Some(id) = file_id(&file) {
                    // PERF-ALLOW(hot-loop-alloc): the key outlives the answer
                    let names = covered.listed.entry(id.to_owned()).or_default();
                    // PERF-ALLOW(hot-loop-alloc): once per staged file
                    let encoded = Path::from(file.as_str()).to_string();
                    names.push(Name { raw: file, encoded });
                }
            }
            covered
                .last
                .entry(last.directory)
                .and_modify(|number| *number = last.number.min(*number))
                .or_insert(last.number);
        }
        covered
    }

    pub fn is_empty(&self) -> bool {
        self.last.is_empty()
    }

    /// Whether the rows of a file are already known, by its path in a manifest.
    /// It has the name as it is in staging.
    pub fn has_manifest_path(&self, path: &str) -> bool {
        self.contains(path, |name| &name.raw)
    }

    /// The same by the path that listing the store gives. Object stores have
    /// custom partition values with encoded characters in their keys. In a
    /// local directory, files have their names as they are.
    pub fn has_listed_path(&self, path: &Path, is_local: bool) -> bool {
        self.contains(path.as_ref(), |name| match is_local {
            true => &name.raw,
            false => &name.encoded,
        })
    }

    // Files of one conversion can have the same id if an older version made
    // them. So `50%25` must not pass for the encoded `50%`.
    fn contains(&self, path: &str, spelling: impl Fn(&Name) -> &str) -> bool {
        let Some(id) = file_id(path) else {
            return false;
        };
        let number = id
            .get(..ulid::ULID_LEN)
            .and_then(|id| Ulid::from_string(id).ok())
            .map(FileNumber::of);
        if number.is_some_and(|file| {
            self.last
                .get(&file.directory)
                .is_some_and(|last| file.number > *last)
        }) {
            return true;
        }
        self.listed.get(id).is_some_and(|names| {
            // An upload only replaces dots with slashes.
            let path = path.replace('/', ".");
            names.iter().any(|name| {
                let directory = path.strip_suffix(spelling(name));
                directory.is_some_and(|directory| directory.ends_with('.'))
            })
        })
    }
}

fn file_id(path: &str) -> Option<&str> {
    path.rsplit_once(".data.").map(|(_, id)| id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(directory: u64, number: u64) -> Ulid {
        Ulid::from_parts(0, u128::from(directory) << 40 | u128::from(number))
    }

    #[test]
    fn files_with_answered_rows_are_covered_wherever_they_are_stored() {
        let staged = |minute: u32, partition: &str, id: Ulid| {
            format!("date=2026-01-02.hour=03.minute={minute:02}.{partition}host.data.{id}.parquet")
        };
        let last = |number| FileNumber {
            directory: 7,
            number,
        };
        let covered = CoveredFiles::new([
            StagedCoverage {
                files: vec![
                    staged(4, "", id(7, 9)),
                    staged(4, "city=a b%.", id(1, 1)).replace(".parquet", "-1.parquet"),
                ],
                last: last(9),
            },
            StagedCoverage {
                files: vec![],
                last: FileNumber {
                    directory: 8,
                    number: 0,
                },
            },
        ]);
        // As `stream_relative_path` has it.
        let uploaded = |name: &str, parts| {
            let relative = name.replacen('.', "/", parts);
            format!("some/prefix/app.data.x/{relative}")
        };
        for (name, parts, expected) in [
            // Listed, with or without a custom partition.
            (staged(4, "", id(7, 9)), 3, true),
            (
                staged(4, "city=a b%.", id(1, 1)).replace(".parquet", "-1.parquet"),
                4,
                true,
            ),
            // Of the same conversion as one that is listed, but finished.
            (staged(5, "", id(7, 9)), 3, false),
            (staged(4, "city=b.", id(1, 1)), 4, false),
            // Committed before the answer, or started after it.
            (staged(4, "", id(7, 8)), 3, false),
            (staged(4, "", id(7, 10)), 3, true),
            (staged(4, "", id(8, 1)), 3, true),
            // From another ingestor, or an older version.
            (staged(4, "", id(9, 100)), 3, false),
            (staged(4, "", Ulid::new()), 3, false),
        ] {
            // As `ObjectStorage::absolute_url` spells it for manifests, which is
            // also what listing a local directory gives.
            let raw = Path::parse(uploaded(&name, parts)).unwrap();
            assert_eq!(covered.has_manifest_path(raw.as_ref()), expected, "{raw}");
            assert_eq!(covered.has_listed_path(&raw, true), expected, "{raw}");
            // As `to_object_store_path` spells the key for the upload.
            let key = Path::from(uploaded(&name, parts));
            assert_eq!(covered.has_listed_path(&key, false), expected, "{key}");
        }
        assert!(!covered.has_manifest_path("app/date=2020-01-01/old.parquet"));
        let newer = uploaded(&staged(4, "", id(7, 10)), 3);
        assert!(!CoveredFiles::default().has_manifest_path(&newer));
    }

    /// The names have an id that says nothing, as from an older version.
    #[test]
    fn values_that_object_stores_encode_are_told_apart() {
        let values = [
            "München",
            "São Paulo",
            "50%",
            "50%25",
            "50%2525",
            "tag#1",
            "tag%231",
            "a.b",
            "~x|y",
        ];
        let id = Ulid::new();
        let name = |value: &str| {
            format!("date=2026-01-02.hour=03.minute=04.city={value}.host.data.{id}.parquet")
        };
        let uploaded = |value| format!("app/{}", name(value).replacen('.', "/", 4));
        for listed in values {
            let covered = CoveredFiles::new([StagedCoverage {
                files: vec![name(listed)],
                last: FileNumber::of(Ulid::new()),
            }]);
            for value in values {
                let raw = Path::parse(uploaded(value)).unwrap();
                let key = Path::from(uploaded(value));
                let expected = value == listed;
                assert_eq!(covered.has_manifest_path(raw.as_ref()), expected, "{raw}");
                assert_eq!(covered.has_listed_path(&raw, true), expected, "{raw}");
                assert_eq!(covered.has_listed_path(&key, false), expected, "{key}");
            }
        }
    }

    #[test]
    fn answers_say_that_they_have_staged_rows_only() {
        let schema = Schema::empty();
        assert_eq!(StagedCoverage::of_answer(&schema).unwrap(), None);
        let coverage = StagedCoverage {
            files: vec!["date=2026-01-02.hour=03.minute=04.a\"b.data.x.parquet".into()],
            last: FileNumber::of(Ulid::new()),
        };
        let mut answer = coverage.add_to(&schema);
        assert_eq!(StagedCoverage::of_answer(&answer).unwrap(), Some(coverage));
        // Not taken for an answer with all rows.
        let unknown = Arc::make_mut(&mut answer);
        unknown.metadata.insert(METADATA_KEY.into(), "{}".into());
        assert!(StagedCoverage::of_answer(&answer).is_err());
    }
}
