//! The settings values a reader needs to show a library (docs/format/settings.md, devices.md "`collection.json`"):
//! people's names, the folder templates, categories and companion folders, each read from its envelope's `value` as the
//! apps read it.
//!
//! A file whose value doesn't have the required keys, with the types the spec gives, is unreadable (None). In lists the
//! apps read one element at a time (template `rules`, `companionFolders`), an element that isn't understood (a kind or
//! option a later app added) is skipped, not the file. `to_json` writes a value back as the apps encode it, for the
//! conformance tests; it isn't a writer of the files, which keep keys this crate doesn't read.

use crate::json::{Json, ObjectBuilder};

/// A person's month and day of birth: no year (older files' `year` is ignored).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Birthday {
    pub month: i64,
    pub day: i64,
}

/// `people/<uuid>.json`, kind `person`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Person {
    pub name: String,
    pub birthday: Option<Birthday>,
}

impl Person {
    pub fn from_value(value: &Json) -> Option<Person> {
        let birthday = match value.get("birthday") {
            None | Some(Json::Null) => None,
            Some(birthday) => Some(Birthday { month: birthday.get("month")?.as_i64()?, day: birthday.get("day")?.as_i64()? }),
        };
        Some(Person { name: value.get("name")?.as_str()?.to_string(), birthday })
    }

    pub fn to_json(&self) -> Json {
        let birthday = self.birthday.map(|b| ObjectBuilder::new().set("month", b.month).set("day", b.day).build());
        ObjectBuilder::new().set("name", self.name.as_str()).maybe("birthday", birthday).build()
    }
}

/// What a folder template sorts into.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TemplateKind {
    Events,
    Categories,
    Documents,
    Folders,
    Other,
}

impl TemplateKind {
    pub const ALL: [TemplateKind; 5] =
        [TemplateKind::Events, TemplateKind::Categories, TemplateKind::Documents, TemplateKind::Folders, TemplateKind::Other];

    pub fn as_str(self) -> &'static str {
        match self {
            TemplateKind::Events => "Events",
            TemplateKind::Categories => "Categories",
            TemplateKind::Documents => "Documents",
            TemplateKind::Folders => "Folders",
            TemplateKind::Other => "Other",
        }
    }
    pub fn parse(text: &str) -> Option<TemplateKind> {
        TemplateKind::ALL.into_iter().find(|kind| kind.as_str() == text)
    }
}

/// One of `templates.json`'s `rules`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TemplateRule {
    /// Uppercase, as the apps write UUIDs (`uuid`).
    pub id: String,
    pub kind: TemplateKind,
    pub pattern: String,
    pub enabled: bool,
    pub confirmed: bool,
    pub partial_dates: Option<bool>,
    pub not_categories: Option<Vec<String>>,
}

impl TemplateRule {
    pub fn from_value(value: &Json) -> Option<TemplateRule> {
        Some(TemplateRule {
            id: uuid(value.get("id")?)?,
            kind: TemplateKind::parse(value.get("kind")?.as_str()?)?,
            pattern: value.get("pattern")?.as_str()?.to_string(),
            enabled: value.get("enabled")?.as_bool()?,
            confirmed: value.get("confirmed")?.as_bool()?,
            partial_dates: optional(value, "partialDates", Json::as_bool)?,
            not_categories: optional(value, "notCategories", strings)?,
        })
    }

    pub fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .set("id", self.id.as_str())
            .set("kind", self.kind.as_str())
            .set("pattern", self.pattern.as_str())
            .set("enabled", self.enabled)
            .set("confirmed", self.confirmed)
            .maybe("partialDates", self.partial_dates)
            .maybe("notCategories", self.not_categories.as_ref().map(|names| string_array(names)))
            .build()
    }
}

/// `templates.json`, kind `templates`: the folder templates. Its other keys (how event sections are named) aren't
/// read here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Templates {
    pub rules: Vec<TemplateRule>,
}

impl Templates {
    pub fn from_value(value: &Json) -> Option<Templates> {
        Some(Templates { rules: known_elements(value.get("rules")?, TemplateRule::from_value)? })
    }

    pub fn to_json(&self) -> Json {
        ObjectBuilder::new().set("rules", Json::Array(self.rules.iter().map(TemplateRule::to_json).collect())).build()
    }
}

/// `categories/<uuid>.json`, kind `category`, as far as its folders go. Its `setup` isn't read here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Category {
    /// The template rule it follows, uppercase (`uuid`).
    pub rule: String,
    /// Its folder path, which is also its name.
    pub destination: String,
    pub archive_aliases: Option<Vec<String>>,
}

impl Category {
    pub fn from_value(value: &Json) -> Option<Category> {
        Some(Category {
            rule: uuid(value.get("rule")?)?,
            destination: value.get("destination")?.as_str()?.to_string(),
            archive_aliases: optional(value, "archiveAliases", strings)?,
        })
    }

    pub fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .set("rule", self.rule.as_str())
            .set("destination", self.destination.as_str())
            .maybe("archiveAliases", self.archive_aliases.as_ref().map(|names| string_array(names)))
            .build()
    }
}

/// How a companion folder's name is found in a folder's name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CompanionMatch {
    /// The folder is named the name.
    Name,
    /// The name is a whole word or phrase of the folder's name.
    Word,
}

/// One of `collection.json`'s `companionFolders`: a folder that holds other versions of an event's photos.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompanionFolder {
    pub name: String,
    pub show_in_library: bool,
    pub added_manually: Option<bool>,
    /// `match`: absent is `Name`.
    pub matching: CompanionMatch,
    /// `matchCase`: absent is false.
    pub match_case: bool,
}

impl CompanionFolder {
    pub fn from_value(value: &Json) -> Option<CompanionFolder> {
        let matching = match optional(value, "match", Json::as_str)? {
            None | Some("name") => CompanionMatch::Name,
            Some("word") => CompanionMatch::Word,
            Some(_) => return None,
        };
        Some(CompanionFolder {
            name: value.get("name")?.as_str()?.to_string(),
            show_in_library: value.get("showInLibrary")?.as_bool()?,
            added_manually: optional(value, "addedManually", Json::as_bool)?,
            matching,
            match_case: optional(value, "matchCase", Json::as_bool)?.unwrap_or(false),
        })
    }

    /// As the apps encode it: the defaults (`match` `name`, `matchCase` false) left out.
    pub fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .set("name", self.name.as_str())
            .set("showInLibrary", self.show_in_library)
            .maybe("addedManually", self.added_manually)
            .maybe("match", (self.matching == CompanionMatch::Word).then_some("word"))
            .maybe("matchCase", self.match_case.then_some(true))
            .build()
    }
}

/// `collection.json`'s companion folders. None when the file has no `companionFolders`.
pub fn companion_folders(collection: &Json) -> Option<Vec<CompanionFolder>> {
    known_elements(collection.get("companionFolders")?, CompanionFolder::from_value)
}

/// A UUID in its 8-4-4-4-12 hex form, either case, made uppercase as the apps write it.
fn uuid(value: &Json) -> Option<String> {
    let text = value.as_str()?;
    let groups: Vec<&str> = text.split('-').collect();
    let shaped =
        groups.iter().map(|group| group.len()).eq([8, 4, 4, 4, 12]) && groups.iter().all(|group| group.bytes().all(|byte| byte.is_ascii_hexdigit()));
    shaped.then(|| text.to_ascii_uppercase())
}

/// A key that may be absent (or null): Some(None) then, None when it's there with the wrong type.
fn optional<'a, T>(value: &'a Json, key: &str, read: impl Fn(&'a Json) -> Option<T>) -> Option<Option<T>> {
    match value.get(key) {
        None | Some(Json::Null) => Some(None),
        Some(present) => read(present).map(Some),
    }
}

fn strings(value: &Json) -> Option<Vec<String>> {
    value.as_array()?.iter().map(|item| item.as_str().map(str::to_string)).collect()
}

fn string_array(names: &[String]) -> Json {
    Json::Array(names.iter().map(|name| Json::from(name.as_str())).collect())
}

/// The elements of a list this build understands; None when it isn't a list.
fn known_elements<T>(list: &Json, read: impl Fn(&Json) -> Option<T>) -> Option<Vec<T>> {
    Some(list.as_array()?.iter().filter_map(read).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuids_are_checked_and_made_uppercase() {
        assert_eq!(uuid(&Json::from("0f8e2c3a-5b7d-4e1f-9a2b-3c4d5e6f7a8b")).as_deref(), Some("0F8E2C3A-5B7D-4E1F-9A2B-3C4D5E6F7A8B"));
        for bad in ["not a uuid", "0f8e2c3a5b7d4e1f9a2b3c4d5e6f7a8b", "0f8e2c3a-5b7d-4e1f-9a2b-3c4d5e6f7a8g", ""] {
            assert_eq!(uuid(&Json::from(bad)), None, "{bad:?}");
        }
    }
}
