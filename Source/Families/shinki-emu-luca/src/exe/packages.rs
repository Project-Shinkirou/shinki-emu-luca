//! Authoritative package declarations are bare names. A path embedded in
//! an update check can refer to a different edition installed alongside it.
use super::{DEFAULT_STRING_BUDGET, DEFAULT_STRING_MAX, DEFAULT_STRING_MIN, ExeImage};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Packages(BTreeMap<String, String>);

fn family(name: &str) -> Option<&str> {
    let stem = name.strip_suffix(".pak")?;
    let prefix = stem.trim_end_matches(|c: char| c.is_ascii_digit());
    matches!(prefix, "script" | "param").then_some(prefix)
}

impl Packages {
    pub(crate) fn names(strings: &[String]) -> Self {
        let mut sets: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for s in strings {
            let name = s.to_ascii_lowercase();
            if let Some(key) = family(&name) {
                sets.entry(key.to_owned()).or_default().insert(name);
            }
        }
        Self(
            sets.into_iter()
                .filter_map(|(key, mut s)| (s.len() == 1).then(|| (key, s.pop_first().unwrap())))
                .collect(),
        )
    }
    pub(crate) fn image(image: &ExeImage) -> Self {
        Self::names(&image.ascii_strings(
            Some(&[".rdata", ".data"]),
            DEFAULT_STRING_MIN,
            DEFAULT_STRING_MAX,
            DEFAULT_STRING_BUDGET,
        ))
    }

    /// Drop only a competing numbered sibling in the same directory.
    /// A distinct overlay folder or a differently named script pack remains
    /// eligible. A lone file works even if a distributor renamed it.
    pub(crate) fn filter(&self, files: &mut Vec<PathBuf>) {
        if self.0.is_empty() {
            return;
        }
        let name = |p: &Path| p.file_name()?.to_str().map(str::to_ascii_lowercase);
        let selected: BTreeSet<_> = files
            .iter()
            .filter_map(|path| {
                let base = name(path)?;
                let key = family(&base)?;
                (self.0.get(key) == Some(&base))
                    .then(|| (path.parent().map(Path::to_path_buf), key.to_owned()))
            })
            .collect();
        files.retain(|path| {
            let Some(base) = name(path) else {
                return true;
            };
            let Some(key) = family(&base) else {
                return true;
            };
            self.0.get(key) == Some(&base)
                || !selected.contains(&(path.parent().map(Path::to_path_buf), key.to_owned()))
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unselected_siblings_do_not_change_boot_or_future_lookups() {
        let source = ["Script.pak", "files/Script7.pak", "Param.pak"].map(String::from);
        let mut paths = [
            "SCRIPT.PAK",
            "script7.pak",
            "param.pak",
            "param7.pak",
            "patch/script7.pak",
            "image/cg7.pak",
        ]
        .map(PathBuf::from)
        .to_vec();
        Packages::names(&source).filter(&mut paths);
        assert_eq!(
            paths,
            [
                "SCRIPT.PAK",
                "param.pak",
                "patch/script7.pak",
                "image/cg7.pak"
            ]
            .map(PathBuf::from)
        );
        let mut paths = ["Script.pak", "script7.pak", "sub/Script.pak"]
            .map(PathBuf::from)
            .to_vec();
        Packages::names(&["Script7.pak".into()]).filter(&mut paths);
        assert_eq!(paths, ["script7.pak", "sub/Script.pak"].map(PathBuf::from));
    }
    #[test]
    fn ambiguous_declarations_never_select_a_specific_number() {
        let mut files = ["script7.pak", "script9.pak"].map(PathBuf::from).to_vec();
        Packages::names(&["script9.pak".into(), "script7.pak".into()]).filter(&mut files);
        assert_eq!(files.len(), 2);
    }
}
