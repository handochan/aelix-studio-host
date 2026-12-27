use serde::{Deserialize, Serialize};

/// Catalog id of the Aelix that Studio launches, the only agent that takes an
/// Aelix profile when a session starts.
pub const BUILTIN_AELIX_AGENT_ID: &str = "builtin-aelix";

/// One exact version of an Aelix profile, as aelix-acp reports it
/// (docs/studio-integration.md, "Studio session profiles, tools, and project
/// selections"). A file with other contents, or in another scope, is another
/// ref under the same name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AelixProfileRef {
    pub name: String,
    pub scope: String,
    pub revision: String,
}

impl AelixProfileRef {
    /// Whether this can name a profile at all. Aelix-acp also refuses names that
    /// look like a credential, and any ref that differs from the current profile.
    pub fn is_valid(&self) -> bool {
        let name = self.name.as_str();
        (1..=256).contains(&name.chars().count())
            && name == name.trim()
            && !matches!(name, "." | ".." | "--none")
            && !name.contains(['/', '\\', ':'])
            && !name.contains(char::is_control)
            && matches!(self.scope.as_str(), "bundled" | "user" | "project")
            && self.revision.strip_prefix("sha256:").is_some_and(|hash| {
                hash.len() == 64
                    && hash
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quiet() -> AelixProfileRef {
        AelixProfileRef {
            name: "quiet".into(),
            scope: "user".into(),
            revision: format!("sha256:{}", "1d".repeat(32)),
        }
    }

    #[test]
    fn a_ref_names_one_profile_file() {
        let with = |change: fn(&mut AelixProfileRef)| {
            let mut profile = quiet();
            change(&mut profile);
            profile.is_valid()
        };
        assert!(quiet().is_valid());
        assert!(with(|profile| profile.name = "검토".into()));
        let changes: [fn(&mut AelixProfileRef); 13] = [
            |profile| profile.name = String::new(),
            |profile| profile.name = " quiet".into(),
            |profile| profile.name = "--none".into(),
            |profile| profile.name = "../quiet".into(),
            |profile| profile.name = "C:quiet".into(),
            |profile| profile.name = "quiet\n".into(),
            |profile| profile.name = "q\u{7}uiet".into(),
            |profile| profile.name = "a".repeat(257),
            |profile| profile.scope = "explicit".into(),
            |profile| profile.scope = "User".into(),
            |profile| profile.revision = profile.revision.replace("sha256:", ""),
            |profile| profile.revision = profile.revision.to_uppercase(),
            |profile| profile.revision.truncate(70),
        ];
        for change in changes {
            assert!(!with(change));
        }
    }

    #[test]
    fn a_ref_has_no_other_members() {
        let mut value = serde_json::to_value(quiet()).unwrap();
        assert_eq!(
            serde_json::from_value::<AelixProfileRef>(value.clone()).unwrap(),
            quiet()
        );
        value["path"] = "quiet.md".into();
        assert!(serde_json::from_value::<AelixProfileRef>(value).is_err());
    }
}
