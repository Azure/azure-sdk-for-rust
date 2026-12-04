// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! The spec harness's own command-line options, separated from libtest's.

use crate::{
    config::CONFIG_ARG,
    pool::NO_CLEANUP_ARG,
    results::{NO_PRUNE_ARG, RESULTS_DIR_ARG},
};
use std::{ffi::OsString, path::PathBuf};

/// Command-line options for the spec harness.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct HarnessArgs {
    /// `--results-dir <dir>`: where to write result files.
    pub results_dir: Option<PathBuf>,
    /// `--config <path>`: the TOML run configuration.
    pub config: Option<PathBuf>,
    /// `--group <name>` replaces configured groups; `--all` selects every group.
    pub groups: Option<Vec<String>>,
    /// `--no-cleanup`: keep every database and container the run creates.
    pub no_cleanup: bool,
    /// `--no-prune`: keep every earlier run's results.
    pub no_prune: bool,
    /// Everything else, for `libtest-mimic`.
    pub libtest: Vec<OsString>,
}

impl HarnessArgs {
    /// Removes the harness options (`--name <value>`, `--name=<value>`, or a
    /// bare flag) from `args`.
    pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Self, String> {
        let mut parsed = Self::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let text = arg.to_string_lossy().into_owned();
            if text == NO_CLEANUP_ARG {
                parsed.no_cleanup = true;
                continue;
            }
            if text == NO_PRUNE_ARG {
                parsed.no_prune = true;
                continue;
            }
            if text == "--all" {
                if parsed
                    .groups
                    .as_ref()
                    .is_some_and(|groups| !groups.is_empty())
                {
                    return Err("--all cannot be combined with --group".into());
                }
                parsed.groups = Some(Vec::new());
                continue;
            }
            if text == "--group" || text.starts_with("--group=") {
                let group = if text == "--group" {
                    args.next()
                        .ok_or("--group needs a group name")?
                        .into_string()
                        .map_err(|_| "--group needs a UTF-8 group name")?
                } else {
                    text["--group=".len()..].to_owned()
                };
                if group.is_empty() || group.starts_with('-') {
                    return Err("--group needs a group name".into());
                }
                if parsed.groups.as_ref().is_some_and(Vec::is_empty) {
                    return Err("--all cannot be combined with --group".into());
                }
                parsed.groups.get_or_insert_with(Vec::new).push(group);
                continue;
            }
            let mut matched = false;
            for (name, slot) in [
                (RESULTS_DIR_ARG, &mut parsed.results_dir),
                (CONFIG_ARG, &mut parsed.config),
            ] {
                if text == name {
                    let value = args.next().ok_or_else(|| format!("{name} needs a path"))?;
                    *slot = Some(PathBuf::from(value));
                } else if let Some(value) = text.strip_prefix(&format!("{name}=")) {
                    *slot = Some(PathBuf::from(value));
                } else {
                    continue;
                }
                matched = true;
                break;
            }
            if !matched {
                parsed.libtest.push(arg);
            }
        }
        Ok(parsed)
    }
}

#[cfg(test)]
mod tests {
    use super::{HarnessArgs, OsString, PathBuf};

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn harness_options_are_removed_from_libtest_args() {
        let parsed = HarnessArgs::parse(args(&[
            "spec",
            "--results-dir",
            "out",
            "--exact",
            "--config",
            "run.toml",
            "--no-cleanup",
            "--no-prune",
            "x",
        ]))
        .unwrap();
        assert!(parsed.no_cleanup);
        assert!(parsed.no_prune);
        assert_eq!(parsed.results_dir, Some(PathBuf::from("out")));
        assert_eq!(parsed.config, Some(PathBuf::from("run.toml")));
        assert_eq!(parsed.libtest, args(&["spec", "--exact", "x"]));
    }

    #[test]
    fn options_accept_equals_form() {
        let parsed =
            HarnessArgs::parse(args(&["spec", "--results-dir=a/b", "--config=c.toml"])).unwrap();
        assert_eq!(parsed.results_dir, Some(PathBuf::from("a/b")));
        assert_eq!(parsed.config, Some(PathBuf::from("c.toml")));
        assert_eq!(parsed.libtest, args(&["spec"]));
    }

    #[test]
    fn options_need_a_value() {
        assert!(HarnessArgs::parse(args(&["spec", "--results-dir"])).is_err());
        assert!(HarnessArgs::parse(args(&["spec", "--config"])).is_err());
    }

    #[test]
    fn options_are_optional() {
        let parsed = HarnessArgs::parse(args(&["spec", "--list"])).unwrap();
        assert_eq!(parsed.results_dir, None);
        assert_eq!(parsed.config, None);
        assert_eq!(parsed.groups, None);
        assert!(!parsed.no_cleanup);
        assert!(!parsed.no_prune);
        assert_eq!(parsed.libtest, args(&["spec", "--list"]));
    }

    #[test]
    fn groups_repeat_and_accept_equals_without_becoming_libtest_filters() {
        let parsed = HarnessArgs::parse(args(&[
            "spec",
            "--group",
            "items",
            "--group=query",
            "--list",
            "continuation",
        ]))
        .unwrap();
        assert_eq!(parsed.groups, Some(vec!["items".into(), "query".into()]));
        assert_eq!(parsed.libtest, args(&["spec", "--list", "continuation"]));
        let all = HarnessArgs::parse(args(&["spec", "--all", "--list"])).unwrap();
        assert_eq!(all.groups, Some(Vec::new()));
        assert_eq!(all.libtest, args(&["spec", "--list"]));
    }

    #[test]
    fn groups_reject_missing_values_and_conflicting_selection() {
        for list in [
            vec!["spec", "--group"],
            vec!["spec", "--group="],
            vec!["spec", "--group", "--list"],
            vec!["spec", "--all", "--group", "items"],
            vec!["spec", "--group=items", "--all"],
        ] {
            assert!(HarnessArgs::parse(args(&list)).is_err(), "{list:?}");
        }
    }
}
