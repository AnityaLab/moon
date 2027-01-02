// moon: The build system and package manager for MoonBit.
// Copyright (C) 2026 International Digital Economy Academy
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND,
// either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
//
// For inquiries, you can contact us via e-mail at jichuruanjian@idea.edu.cn.

//! Metadata from the locally synchronized Git index.

mod sync;

use super::{RegistryConfig, RegistryVersionInfo};
use anyhow::Context;
use indexmap::IndexMap;
use moonutil::{
    MoonHomeLayout, dependency::SourceDependencyInfo, module_name::ModuleName, user_log::UserLog,
};
use once_cell::sync::OnceCell;
use semver::Version;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
};
use sync::RegistryIndexUpdate;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct RegistryIndexEntry {
    version: String,
    #[serde(default)]
    deps: IndexMap<String, SourceDependencyInfo>,
    checksum: String,
    #[serde(default)]
    yanked: bool,
    #[serde(rename = "yanked_reason")]
    yanked_reason: Option<String>,
}

type ModuleVersions = BTreeMap<Version, RegistryIndexEntry>;
type ModuleVersionsCell = Arc<OnceCell<Arc<ModuleVersions>>>;

pub(super) struct GitIndex {
    home: MoonHomeLayout,
    // The checkout contains the complete index. Retain parsed module files so
    // version and checksum queries use the same records until the next sync.
    parsed_modules: Mutex<HashMap<ModuleName, ModuleVersionsCell>>,
}

impl GitIndex {
    pub(super) fn new(home: MoonHomeLayout) -> Self {
        Self {
            home,
            parsed_modules: Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn sync(&self, config: &RegistryConfig, user_log: &UserLog) -> anyhow::Result<()> {
        let outcome = sync::sync(&self.home, config, user_log)?;
        self.parsed_modules.lock().unwrap().clear();
        log_sync_outcome(outcome, user_log);
        Ok(())
    }

    pub(super) fn query_latest_version(
        &self,
        config: &RegistryConfig,
        name: &ModuleName,
        user_log: &UserLog,
    ) -> anyhow::Result<Version> {
        let had_index = self.home.registry_index_dir().exists();
        self.sync(config, user_log).map_err(|error| {
            super::RegistryUnavailable(error.context("Failed to update registry index"))
        })?;
        let version = match self.latest_version(name) {
            Ok(version) => version,
            Err(error) if error.is::<super::RegistryModuleNotFound>() => {
                return Err(error).with_context(|| {
                    if had_index {
                        format!("Module `{name}` not found in registry")
                    } else {
                        format!("Module `{name}` not found in registry after updating the index")
                    }
                });
            }
            Err(error) => return Err(error),
        };
        version.with_context(|| format!("Module `{name}` has no version information"))
    }

    pub(super) fn cached_latest_version(
        &self,
        name: &ModuleName,
    ) -> anyhow::Result<Option<Version>> {
        match self.latest_version(name) {
            Err(error) if error.is::<super::RegistryModuleNotFound>() => Ok(None),
            result => result,
        }
    }

    fn all_versions_of(&self, name: &ModuleName) -> anyhow::Result<Arc<ModuleVersions>> {
        let parsed = Arc::clone(
            self.parsed_modules
                .lock()
                .unwrap()
                .entry(name.clone())
                .or_default(),
        );
        // Only queries for the same module wait for its file to be parsed.
        // Synchronous and asynchronous callers use this same initialization.
        parsed
            .get_or_try_init(|| {
                let index_file = self.resolve_index_file(name)?;
                tracing::debug!(module = %name, path = %index_file.display(), "reading registry index");
                let file = std::fs::File::open(index_file)
                    .map_err(|error| index_read_error(name, error))?;
                parse_versions(name, std::io::BufReader::new(file)).map(Arc::new)
            })
            .map(Arc::clone)
    }

    pub(super) fn resolve_index_file(
        &self,
        name: &ModuleName,
    ) -> anyhow::Result<std::path::PathBuf> {
        match resolve_exact_index_file(&self.home.registry_index_dir(), name) {
            Ok(IndexFileLookup::Exact(path)) => Ok(path),
            Ok(IndexFileLookup::CaseMismatch(canonical)) => Err(anyhow::Error::new(
                super::RegistryModuleNotFound(name.clone()),
            )
            .context(format!(
                "Module names are case-sensitive. Do you mean `{canonical}`?"
            ))),
            Ok(IndexFileLookup::NotFound) => {
                Err(super::RegistryModuleNotFound(name.clone()).into())
            }
            Err(error) => Err(index_read_error(name, error)),
        }
    }

    pub(super) async fn version_info_async(
        self: &Arc<Self>,
        name: &ModuleName,
        version: &Version,
    ) -> anyhow::Result<RegistryVersionInfo> {
        let index = Arc::clone(self);
        let name = name.clone();
        let version = version.clone();
        tokio::task::spawn_blocking(move || {
            index
                .version_info(&name, &version)?
                .ok_or_else(|| super::RegistryVersionNotFound { name, version }.into())
        })
        .await?
    }

    pub(super) fn source_archive_checksum(
        &self,
        name: &ModuleName,
        version: &Version,
    ) -> anyhow::Result<String> {
        self.all_versions_of(name)?
            .get(version)
            .map(|entry| entry.checksum.clone())
            .with_context(|| {
                format!(
                    "No description found for version {} in index file {:?}",
                    version,
                    self.home.registry_index_file(name),
                )
            })
    }

    pub(super) fn version_info(
        &self,
        name: &ModuleName,
        version: &Version,
    ) -> anyhow::Result<Option<RegistryVersionInfo>> {
        Ok(self
            .all_versions_of(name)?
            .get(version)
            .map(|entry| RegistryVersionInfo {
                deps: entry.deps.clone(),
                yanked: entry.yanked,
                yanked_reason: entry.yanked_reason.clone(),
            }))
    }

    fn latest_version(&self, name: &ModuleName) -> anyhow::Result<Option<Version>> {
        Ok(self
            .all_versions_of(name)?
            .last_key_value()
            .map(|(version, _)| version.clone()))
    }
}

enum IndexFileLookup {
    Exact(std::path::PathBuf),
    CaseMismatch(ModuleName),
    NotFound,
}

fn resolve_exact_index_file(
    registry_index_dir: &std::path::Path,
    name: &ModuleName,
) -> std::io::Result<IndexFileLookup> {
    if name.username.is_empty() || name.unqual.is_empty() {
        return Ok(IndexFileLookup::NotFound);
    }
    let unqual_segments: Vec<&str> = name.unqual.split('/').collect();
    if unqual_segments
        .iter()
        .any(|segment| segment.is_empty() || *segment == "." || *segment == "..")
        || name.username.as_str() == "."
        || name.username.as_str() == ".."
    {
        return Ok(IndexFileLookup::NotFound);
    }

    let mut expected = Vec::with_capacity(unqual_segments.len() + 1);
    expected.push(name.username.to_string());
    for segment in &unqual_segments[..unqual_segments.len() - 1] {
        expected.push((*segment).to_string());
    }
    expected.push(format!(
        "{}.index",
        unqual_segments[unqual_segments.len() - 1]
    ));

    let mut current = registry_index_dir.join("user");
    let mut actual_segments = Vec::with_capacity(expected.len());
    let mut exact = true;

    for expected_segment in &expected {
        let entries = match std::fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(IndexFileLookup::NotFound);
            }
            Err(error) => return Err(error),
        };

        let mut matched_exact = false;
        let mut case_fallback: Option<String> = None;
        for entry in entries {
            let entry = entry?;
            let file_name = entry.file_name();
            if file_name == std::ffi::OsStr::new(expected_segment) {
                matched_exact = true;
                break;
            }
            if case_fallback.is_none()
                && let Some(candidate) = file_name.to_str()
                && candidate.eq_ignore_ascii_case(expected_segment)
            {
                case_fallback = Some(candidate.to_string());
            }
        }

        if matched_exact {
            current.push(expected_segment);
            actual_segments.push(expected_segment.clone());
        } else if let Some(candidate) = case_fallback {
            exact = false;
            current.push(&candidate);
            actual_segments.push(candidate);
        } else {
            return Ok(IndexFileLookup::NotFound);
        }
    }

    if exact {
        return Ok(IndexFileLookup::Exact(current));
    }

    let last = actual_segments.last().expect("non-empty index path");
    let Some(stripped_last) = last
        .len()
        .checked_sub(".index".len())
        .filter(|&prefix_len| last[prefix_len..].eq_ignore_ascii_case(".index"))
        .map(|prefix_len| &last[..prefix_len])
    else {
        return Ok(IndexFileLookup::NotFound);
    };
    let mut canonical_unqual = String::new();
    for segment in &actual_segments[1..actual_segments.len() - 1] {
        canonical_unqual.push_str(segment);
        canonical_unqual.push('/');
    }
    canonical_unqual.push_str(stripped_last);

    Ok(IndexFileLookup::CaseMismatch(ModuleName {
        username: actual_segments[0].as_str().into(),
        unqual: canonical_unqual.into(),
    }))
}

fn index_read_error(name: &ModuleName, error: std::io::Error) -> anyhow::Error {
    if error.kind() == std::io::ErrorKind::NotFound {
        super::RegistryModuleNotFound(name.clone()).into()
    } else {
        error.into()
    }
}

fn parse_versions(
    name: &ModuleName,
    reader: impl std::io::BufRead,
) -> anyhow::Result<BTreeMap<Version, RegistryIndexEntry>> {
    let mut versions = BTreeMap::new();
    for line in reader.lines() {
        let line = line?;
        let entry = match serde_json_lenient::from_str::<RegistryIndexEntry>(&line) {
            Ok(entry) => entry,
            Err(error) => {
                log::warn!("Error when reading index file of {}: {}", name, error);
                continue;
            }
        };
        versions.insert(Version::parse(&entry.version)?, entry);
    }
    Ok(versions)
}

fn log_sync_outcome(outcome: RegistryIndexUpdate, user_log: &UserLog) {
    match outcome {
        RegistryIndexUpdate::Cloned => user_log.status("Registry index cloned successfully"),
        RegistryIndexUpdate::Updated => user_log.status("Registry index updated successfully"),
        RegistryIndexUpdate::Recloned => {
            user_log.status("Registry index re-cloned successfully");
        }
        RegistryIndexUpdate::ConcurrentUpdateReused => {
            user_log.status("Registry update already completed by another process");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use log::LevelFilter;
    use moonutil::user_log::UserLogEntryLevel;

    #[test]
    fn metadata_and_checksum_share_one_parsed_module() {
        for checksum_first in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let home = MoonHomeLayout::new(root.path().to_owned());
            let name: ModuleName = "test/module".into();
            let version = Version::new(1, 0, 0);
            let path = home.registry_index_file(&name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(
                &path,
                r#"{"version":"1.0.0","deps":{"test/dep":"0.1.0"},"checksum":"original","yanked":true,"yanked_reason":"superseded"}"#,
            )
            .unwrap();
            let index = Arc::new(GitIndex::new(home));
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            if checksum_first {
                assert_eq!(
                    index.source_archive_checksum(&name, &version).unwrap(),
                    "original"
                );
            } else {
                assert!(
                    runtime
                        .block_on(index.version_info_async(&name, &version))
                        .is_ok()
                );
            }

            // A client keeps one observation until it explicitly synchronizes
            // the index, even if another process changes the checkout.
            std::fs::remove_file(path).unwrap();
            assert_eq!(
                index.source_archive_checksum(&name, &version).unwrap(),
                "original"
            );
            let info = runtime
                .block_on(index.version_info_async(&name, &version))
                .unwrap();
            assert!(info.deps.contains_key("test/dep"));
            assert!(info.yanked);
            assert_eq!(info.yanked_reason.as_deref(), Some("superseded"));
        }
    }

    #[test]
    fn registry_update_status_respects_quiet_user_log() {
        let (user_log, capture) = UserLog::captured(LevelFilter::Error);

        log_sync_outcome(RegistryIndexUpdate::Cloned, &user_log);

        assert!(capture.take().is_empty());
    }

    #[test]
    fn registry_update_status_describes_reclone() {
        let (user_log, capture) = UserLog::captured(LevelFilter::Warn);

        log_sync_outcome(RegistryIndexUpdate::Recloned, &user_log);

        let entries = capture.take();
        assert_eq!(entries.len(), 1);
        assert!(
            entries
                .iter()
                .all(|entry| matches!(entry.level, UserLogEntryLevel::Info))
        );
        assert_eq!(
            entries
                .into_iter()
                .map(|entry| entry.message)
                .collect::<Vec<_>>(),
            ["Registry index re-cloned successfully"]
        );
    }

    #[test]
    fn registry_update_status_describes_concurrent_reuse() {
        let (user_log, capture) = UserLog::captured(LevelFilter::Warn);

        log_sync_outcome(RegistryIndexUpdate::ConcurrentUpdateReused, &user_log);

        assert_eq!(
            capture
                .take()
                .into_iter()
                .map(|entry| entry.message)
                .collect::<Vec<_>>(),
            ["Registry update already completed by another process"]
        );
    }

    #[test]
    fn rejects_module_name_with_mismatched_case_and_suggests_canonical() {
        let root = tempfile::tempdir().unwrap();
        let home = MoonHomeLayout::new(root.path().to_owned());
        let canonical: ModuleName = "TheWaWaR/clap".into();
        let version = Version::new(0, 2, 6);
        let path = home.registry_index_file(&canonical);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"version":"0.2.6","deps":{},"checksum":"abc123"}"#,
        )
        .unwrap();

        let index = GitIndex::new(home);
        assert_eq!(
            index.cached_latest_version(&canonical).unwrap(),
            Some(version.clone())
        );

        for wrong_name in ["TheWawaR/clap", "thewawar/clap", "TheWaWaR/CLAP"] {
            let wrong: ModuleName = wrong_name.into();
            assert_eq!(
                index.cached_latest_version(&wrong).unwrap(),
                None,
                "wrong-case lookup `{wrong}` must not resolve cached latest version"
            );
            let err = index
                .version_info(&wrong, &version)
                .expect_err("wrong-case version_info must fail");
            assert!(
                err.is::<crate::registry::RegistryModuleNotFound>(),
                "expected RegistryModuleNotFound for `{wrong}`, got: {err:#}"
            );
            let rendered = format!("{err:#}");
            assert!(
                rendered.contains("case-sensitive") && rendered.contains("TheWaWaR/clap"),
                "expected case-sensitivity hint for `{wrong}`, got: {rendered}"
            );

            let checksum_err = index
                .source_archive_checksum(&wrong, &version)
                .expect_err("wrong-case checksum lookup must fail");
            assert!(checksum_err.is::<crate::registry::RegistryModuleNotFound>());
        }
    }

    #[test]
    fn rejects_mismatched_case_in_versioned_module_path() {
        let root = tempfile::tempdir().unwrap();
        let home = MoonHomeLayout::new(root.path().to_owned());
        let canonical: ModuleName = "TheWaWaR/Clap/v2".into();
        let version = Version::new(2, 0, 0);
        let path = home.registry_index_file(&canonical);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"version":"2.0.0","deps":{},"checksum":"def456"}"#,
        )
        .unwrap();

        let index = GitIndex::new(home);
        assert_eq!(
            index.cached_latest_version(&canonical).unwrap(),
            Some(version.clone())
        );

        for wrong_name in ["TheWaWaR/clap/v2", "thewawar/Clap/v2", "TheWaWaR/Clap/V2"] {
            let wrong: ModuleName = wrong_name.into();
            let err = index
                .version_info(&wrong, &version)
                .expect_err("wrong-case versioned module lookup must fail");
            assert!(err.is::<crate::registry::RegistryModuleNotFound>());
            let rendered = format!("{err:#}");
            assert!(
                rendered.contains("TheWaWaR/Clap/v2"),
                "expected canonical suggestion for `{wrong}`, got: {rendered}"
            );
        }
    }

    #[test]
    fn missing_module_without_case_match_has_no_case_hint() {
        let root = tempfile::tempdir().unwrap();
        let home = MoonHomeLayout::new(root.path().to_owned());
        let canonical: ModuleName = "TheWaWaR/clap".into();
        let path = home.registry_index_file(&canonical);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"version":"0.2.6","deps":{},"checksum":"abc123"}"#,
        )
        .unwrap();

        let index = GitIndex::new(home);
        let missing: ModuleName = "nobody/nonexistent".into();
        let err = index
            .version_info(&missing, &Version::new(0, 1, 0))
            .expect_err("missing module must fail");
        assert!(err.is::<crate::registry::RegistryModuleNotFound>());
        let rendered = format!("{err:#}");
        assert!(
            !rendered.contains("Do you mean"),
            "unexpected suggestion for unrelated missing module: {rendered}"
        );
    }
}
