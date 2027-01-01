//! The editor's form of a reference to a password manager: plain fields per manager, turned into
//! the text the bookmark holds (`nekoterm_store::ExternalRef`) and back. Pure.

use nekoterm_store::ext_secrets::BitwardenField;
use nekoterm_store::{ExternalProvider, ExternalRef};

/// How many fields a manager's reference has at most.
pub const PARTS: usize = 4;

/// Bitwarden's second part: which value of the item ("" is the password).
pub const BW_NOTES: &str = "notes";
pub const BW_CUSTOM: &str = "custom";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefForm {
    pub provider: ExternalProvider,
    pub parts: [String; PARTS],
    /// The stored text while no field was changed: it is written back exactly as it was, also
    /// when this build cannot read it.
    pub stored: Option<String>,
}

/// Why the fields make no reference: the field to show it at, and the words.
pub type PartError = (usize, String);

impl RefForm {
    pub fn new(provider: ExternalProvider) -> RefForm {
        RefForm {
            provider,
            parts: Default::default(),
            stored: None,
        }
    }

    pub fn from_stored(text: &str) -> RefForm {
        let mut f = match ExternalRef::parse(text) {
            Ok(r) => RefForm::from_ref(&r),
            Err(_) => RefForm::new(
                ExternalProvider::ALL
                    .into_iter()
                    .find(|p| text.starts_with(&format!("{}://", p.scheme())))
                    .unwrap_or(ExternalProvider::OnePassword),
            ),
        };
        f.stored = Some(text.to_string());
        f
    }

    fn from_ref(r: &ExternalRef) -> RefForm {
        let mut f = RefForm::new(r.provider());
        let parts: Vec<String> = match r.clone() {
            ExternalRef::OnePassword {
                vault,
                item,
                section,
                field,
            } => vec![vault, item, section.unwrap_or_default(), field],
            ExternalRef::Bitwarden { item, field } => match field {
                BitwardenField::Password => vec![item],
                BitwardenField::Notes => vec![item, BW_NOTES.into()],
                BitwardenField::Custom(name) => vec![item, BW_CUSTOM.into(), name],
            },
            ExternalRef::KeePassXc { entry, attribute } => vec![
                entry,
                if attribute == "Password" {
                    String::new()
                } else {
                    attribute
                },
            ],
            ExternalRef::HashiCorpVault { mount, path, field } => vec![mount, path, field],
            ExternalRef::UnixPass { entry, field } => vec![entry, field.unwrap_or_default()],
        };
        for (slot, v) in f.parts.iter_mut().zip(parts) {
            *slot = v;
        }
        f
    }

    /// A pasted reference, quotes and outer space dropped. The error never repeats the text.
    pub fn from_paste(text: &str) -> Result<RefForm, String> {
        let t = text.trim();
        let t = t
            .strip_prefix('"')
            .and_then(|t| t.strip_suffix('"'))
            .unwrap_or(t);
        let r = ExternalRef::parse(t).map_err(|e| e.to_string())?;
        Ok(RefForm::from_ref(&r))
    }

    /// Change one field. Setting what it already holds changes nothing.
    pub fn set(&mut self, i: usize, v: &str) {
        if let Some(p) = self.parts.get_mut(i)
            && p != v
        {
            *p = v.to_string();
            self.stored = None;
        }
    }

    /// The fields shown, as (index, label, placeholder).
    pub fn fields(&self) -> Vec<(usize, &'static str, &'static str)> {
        match self.provider {
            ExternalProvider::OnePassword => vec![
                (0, "Vault", "Private"),
                (1, "Item", "web server"),
                (2, "Section", "optional"),
                (3, "Field", "password"),
            ],
            ExternalProvider::Bitwarden => {
                let mut v = vec![(0, "Item", "id or exact name")];
                if self.parts[1] == BW_CUSTOM {
                    v.push((2, "Field name", "custom field"));
                }
                v
            }
            ExternalProvider::KeePassXc => vec![
                (0, "Entry", "group/entry"),
                (1, "Attribute", "empty: Password"),
            ],
            ExternalProvider::HashiCorpVault => vec![
                (0, "Mount", "secret"),
                (1, "Path", "servers/web"),
                (2, "Field", "password"),
            ],
            ExternalProvider::UnixPass => vec![
                (0, "Entry", "folder/name"),
                (1, "Field", "empty: the first line"),
            ],
        }
    }

    /// The text the bookmark holds.
    pub fn reference(&self) -> Result<String, PartError> {
        if let Some(s) = &self.stored {
            return Ok(s.clone());
        }
        let shown = self.fields();
        let get = |i: usize| self.parts.get(i).map_or("", |p| p.trim());
        let optional = |i: usize| (!get(i).is_empty()).then(|| get(i).to_string());
        // A separator of this manager's form inside a field would change what it names.
        let banned: &[(usize, &[char])] = match self.provider {
            ExternalProvider::OnePassword => &[
                (0, &['/', '?']),
                (1, &['/', '?']),
                (2, &['/', '?']),
                (3, &['/', '?']),
            ],
            ExternalProvider::Bitwarden => &[(0, &['/', '#'])],
            ExternalProvider::KeePassXc => &[(0, &['#'])],
            ExternalProvider::HashiCorpVault => &[(0, &['/', '#']), (1, &['#'])],
            ExternalProvider::UnixPass => &[(0, &['#']), (1, &[':'])],
        };
        for &(i, label, _) in &shown {
            let v = get(i);
            let may_be_empty = matches!(
                (self.provider, i),
                (ExternalProvider::OnePassword, 2)
                    | (ExternalProvider::KeePassXc, 1)
                    | (ExternalProvider::UnixPass, 1)
            );
            if v.is_empty() && !may_be_empty {
                return Err((i, format!("Enter the {}.", label.to_lowercase())));
            }
            let bad = banned.iter().find(|(b, _)| *b == i).map(|(_, c)| *c);
            if let Some(c) = bad.and_then(|set| v.chars().find(|c| set.contains(c))) {
                return Err((i, format!("This field cannot contain \"{c}\".")));
            }
        }
        let r = match self.provider {
            ExternalProvider::OnePassword => ExternalRef::OnePassword {
                vault: get(0).into(),
                item: get(1).into(),
                section: optional(2),
                field: get(3).into(),
            },
            ExternalProvider::Bitwarden => ExternalRef::Bitwarden {
                item: get(0).into(),
                field: match self.parts[1].as_str() {
                    BW_NOTES => BitwardenField::Notes,
                    BW_CUSTOM => BitwardenField::Custom(get(2).into()),
                    _ => BitwardenField::Password,
                },
            },
            ExternalProvider::KeePassXc => ExternalRef::KeePassXc {
                entry: get(0).into(),
                attribute: optional(1).unwrap_or_else(|| "Password".into()),
            },
            ExternalProvider::HashiCorpVault => ExternalRef::HashiCorpVault {
                mount: get(0).into(),
                path: get(1).into(),
                field: get(2).into(),
            },
            ExternalProvider::UnixPass => ExternalRef::UnixPass {
                entry: get(0).into(),
                field: optional(1),
            },
        };
        let text = r.to_string();
        // The store's own reading of it is the last word.
        match ExternalRef::parse(&text) {
            Ok(back) if back == r => Ok(text),
            Ok(_) => Err((0, "These fields do not make one reference.".into())),
            Err(e) => {
                let mut why = e.to_string();
                if let Some(c) = why.get_mut(0..1) {
                    c.make_ascii_uppercase();
                }
                Err((0, format!("{why}.")))
            }
        }
    }

    /// What is written into the bookmark: [`Self::reference`], or a text the store refuses while
    /// the fields make none (the form's check stops a save before that).
    pub fn text(&self) -> String {
        self.reference()
            .unwrap_or_else(|_| format!("{}://", self.provider.scheme()))
    }
}

/// The text id of one field of a slot's reference.
pub fn field_id(slot: &str, i: usize) -> String {
    format!("ref:{slot}:{i}")
}

pub fn parse_field_id(id: &str) -> Option<(&str, usize)> {
    let (slot, i) = id.strip_prefix("ref:")?.rsplit_once(':')?;
    Some((slot, i.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_managers_reference_goes_to_fields_and_back() {
        for text in [
            "op://Private/web server/password",
            "op://Private/web/Login/password",
            "bw://web",
            "bw://web#notes",
            "bw://web#field:api key",
            "keepassxc://Servers/web",
            "keepassxc://Servers/web#UserName",
            "vault://secret/servers/web#password",
            "pass://servers/web",
            "pass://servers/web#login",
        ] {
            let mut f = RefForm::from_stored(text);
            assert_eq!(f.reference(), Ok(text.to_string()));
            // Also when built from the fields alone.
            f.stored = None;
            assert_eq!(f.reference(), Ok(text.to_string()));
            let (slot, i) = ("hop.a.password", 2);
            assert_eq!(parse_field_id(&field_id(slot, i)), Some((slot, i)));
        }
    }

    #[test]
    fn fields_that_would_name_something_else_are_refused() {
        let mut f = RefForm::new(ExternalProvider::OnePassword);
        assert_eq!(f.reference().map_err(|e| e.0), Err(0));
        f.set(0, "v");
        f.set(1, "a/b");
        f.set(3, "password");
        assert_eq!(f.reference().map_err(|e| e.0), Err(1));
        let mut f = RefForm::new(ExternalProvider::Bitwarden);
        f.set(0, "web#notes");
        assert_eq!(f.reference().map_err(|e| e.0), Err(0));
        let mut f = RefForm::new(ExternalProvider::HashiCorpVault);
        f.set(0, "sys");
        f.set(1, "a");
        f.set(2, "b");
        assert!(f.reference().is_err());
        assert_eq!(f.text(), "vault://");
    }

    #[test]
    fn an_unreadable_reference_is_kept_until_a_field_changes() {
        let mut f = RefForm::from_stored("pass://a?from=a-newer-version#x:y");
        assert_eq!(f.provider, ExternalProvider::UnixPass);
        assert_eq!(
            f.reference(),
            Ok("pass://a?from=a-newer-version#x:y".into())
        );
        f.set(0, "");
        assert!(f.stored.is_some(), "the same value is no change");
        f.set(0, "a");
        assert_eq!(f.reference(), Ok("pass://a".into()));
    }

    #[test]
    fn a_pasted_reference_is_read_and_a_wrong_one_is_not_repeated() {
        let f = RefForm::from_paste("  \"op://v/i/password\"\n").expect("read");
        assert_eq!(f.parts[3], "password");
        assert_eq!(f.stored, None);
        let e = RefForm::from_paste("hunter2").expect_err("not a reference");
        assert!(!e.contains("hunter2"), "{e}");
    }
}
