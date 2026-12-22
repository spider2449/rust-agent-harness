//! Complete spellings for a first identifier or the subject of a rename.
use std::collections::BTreeMap;

use serde::Deserialize;

use super::sequence::token;

/// Equivalent field labels for the opt-in continuation reminder.
#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "Config")]
pub struct ContinuationAliases {
    pub(super) identifiers: Groups,
    pub(super) subjects: Groups,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Config {
    identifiers: Vec<Vec<String>>,
    subjects: Vec<Vec<String>>,
}

impl Default for ContinuationAliases {
    fn default() -> Self {
        Self {
            identifiers: Groups::new(&[
                &["樣本編號", "样本编号", "樣本號碼", "样本号码"],
                &["設備編號", "设备编号"],
                &["器材編號", "器材编号"],
            ]),
            subjects: Groups::new(&[
                &[
                    "專案團隊",
                    "专案团队",
                    "項目團隊",
                    "项目团队",
                    "project team",
                ],
                &["實驗室", "实验室"],
                &[
                    "訪客無線網路",
                    "访客无线网络",
                    "訪客 wi-fi",
                    "访客 wi-fi",
                    "guest wi-fi network",
                ],
            ]),
        }
    }
}

impl TryFrom<Config> for ContinuationAliases {
    type Error = String;

    fn try_from(config: Config) -> Result<Self, String> {
        let mut aliases = Self::default();
        aliases
            .identifiers
            .extend("identifiers", config.identifiers)?;
        aliases.subjects.extend("subjects", config.subjects)?;
        Ok(aliases)
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Groups {
    spellings: Vec<Vec<String>>,
    index: BTreeMap<String, usize>,
}

impl Groups {
    fn new(builtins: &[&[&str]]) -> Self {
        let mut groups = Self::default();
        for group in builtins {
            groups.push(group.iter().map(|label| label.to_string()).collect());
        }
        groups
    }

    fn push(&mut self, labels: Vec<String>) {
        let id = self.spellings.len();
        self.index
            .extend(labels.iter().cloned().map(|label| (label, id)));
        self.spellings.push(labels);
    }

    fn extend(&mut self, kind: &str, groups: Vec<Vec<String>>) -> Result<(), String> {
        let builtins = self.spellings.len();
        for (i, mut labels) in groups.into_iter().enumerate() {
            let path = format!("continuation_aliases.{kind}[{i}]");
            if labels.len() < 2 {
                return Err(format!("{path} requires at least two spellings"));
            }
            let mut extend = None;
            for label in &mut labels {
                label.make_ascii_lowercase();
                if label.len() > 96 || !label.split(' ').all(|word| token(word).is_some()) {
                    return Err(format!(
                        "{path} has invalid label {label:?}. Use letters, digits, hyphens, underscores and single spaces (64 bytes per word, 96 per label)"
                    ));
                }
                if let Some(&id) = self.index.get(label) {
                    // One group can extend a built-in, never join two groups.
                    if id >= builtins || extend.is_some_and(|other| other != id) {
                        return Err(format!("{path} overlaps another group at {label:?}"));
                    }
                    extend = Some(id);
                }
            }
            labels.sort_unstable();
            if labels.windows(2).any(|pair| pair[0] == pair[1]) {
                return Err(format!("{path} repeats a spelling"));
            }
            if let Some(id) = extend {
                // Reindex all built-in spellings together, so another
                // configuration group cannot extend the same set twice.
                labels.extend(std::mem::take(&mut self.spellings[id]));
                labels.sort_unstable();
                labels.dedup();
            }
            self.push(labels);
        }
        Ok(())
    }

    pub(super) fn aliases<'a>(&'a self, label: &'a String) -> &'a [String] {
        match self.index.get(label) {
            Some(&id) => &self.spellings[id],
            None => std::slice::from_ref(label),
        }
    }
}
