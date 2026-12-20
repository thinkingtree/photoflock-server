//! The settings values a reader needs to show a library (docs/format/settings.md, devices.md "`collection.json`"):
//! people's names, the folder templates, categories and companion folders, each read from its file's envelope as the
//! apps read it.
//!
//! Each reader takes the envelope and checks its `kind`. A file whose value doesn't have the required keys, with the
//! types the spec gives, is unreadable (None); keys a reader doesn't need aren't checked, as in the apps. In lists the
//! apps read one element at a time (template `rules`, `companionFolders`), an element that isn't understood (a kind or
//! option a later app added) is skipped, not the file.
//!
//! `to_json` gives a value as the apps encode it, for the conformance tests. It isn't a writer of the files, which keep
//! keys this crate doesn't read.

use crate::envelope::Envelope;
use crate::json::{Json, ObjectBuilder};
use crate::library::is_valid_id;

pub const PERSON_KIND: &str = "person";
pub const PEOPLE_FOLDER: &str = "people";
pub const CATEGORY_KIND: &str = "category";
pub const CATEGORIES_FOLDER: &str = "categories";
pub const TEMPLATES_KIND: &str = "templates";
pub const TEMPLATES_PATH: &str = "templates.json";
pub const COLLECTION_KIND: &str = "collection";

/// A person's month and day of birth: no year (older files' `year` is ignored).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Birthday {
    pub month: i64,
    pub day: i64,
}

/// `people/<uuid>.json`, kind `person`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Person {
    /// The file's ID, uppercase (`uuid`): what rows' `people` and faces files name the person by. Those may spell it
    /// in either case: compare with `same_id`.
    pub id: String,
    pub name: String,
    pub birthday: Option<Birthday>,
}

impl Person {
    pub fn from_envelope(envelope: &Envelope) -> Option<Person> {
        if envelope.kind != PERSON_KIND {
            return None;
        }
        Person::from_value(&envelope.id, &envelope.value)
    }

    #[doc(hidden)]
    pub fn from_value(id: &str, value: &Json) -> Option<Person> {
        let birthday = match value.get("birthday") {
            None | Some(Json::Null) => None,
            Some(birthday) => Some(Birthday { month: birthday.get("month")?.as_i64()?, day: birthday.get("day")?.as_i64()? }),
        };
        Some(Person { id: uuid(id)?, name: value.get("name")?.as_str()?.to_string(), birthday })
    }

    #[doc(hidden)]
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
    /// Uppercase (`uuid`).
    pub id: String,
    pub kind: TemplateKind,
    pub pattern: String,
    pub enabled: bool,
    pub confirmed: bool,
    pub partial_dates: Option<bool>,
    pub not_categories: Option<Vec<String>>,
}

impl TemplateRule {
    #[doc(hidden)]
    pub fn from_value(value: &Json) -> Option<TemplateRule> {
        Some(TemplateRule {
            id: uuid(value.get("id")?.as_str()?)?,
            kind: TemplateKind::parse(value.get("kind")?.as_str()?)?,
            pattern: value.get("pattern")?.as_str()?.to_string(),
            enabled: value.get("enabled")?.as_bool()?,
            confirmed: value.get("confirmed")?.as_bool()?,
            partial_dates: optional(value, "partialDates", Json::as_bool)?,
            not_categories: optional(value, "notCategories", strings)?,
        })
    }

    #[doc(hidden)]
    pub fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .set("id", self.id.as_str())
            .set("kind", self.kind.as_str())
            .set("pattern", self.pattern.as_str())
            .set("enabled", self.enabled)
            .set("confirmed", self.confirmed)
            .maybe("partialDates", self.partial_dates)
            .maybe("notCategories", self.not_categories.clone())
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
    /// None when the file can't be read: the reader then knows no templates (the apps' default templates are for a
    /// library without the file, not one whose file they can't read).
    pub fn from_envelope(envelope: &Envelope) -> Option<Templates> {
        if envelope.kind != TEMPLATES_KIND {
            return None;
        }
        Templates::from_value(&envelope.value)
    }

    #[doc(hidden)]
    pub fn from_value(value: &Json) -> Option<Templates> {
        Some(Templates { rules: known_elements(value.get("rules")?, TemplateRule::from_value)? })
    }

    #[doc(hidden)]
    pub fn to_json(&self) -> Json {
        ObjectBuilder::new().set("rules", Json::Array(self.rules.iter().map(TemplateRule::to_json).collect())).build()
    }
}

/// `categories/<uuid>.json`, kind `category`, as far as its folders go. Its `setup` isn't read here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Category {
    /// The file's ID, uppercase (`uuid`).
    pub id: String,
    /// The template rule it follows, uppercase.
    pub rule: String,
    /// Its folder path, which is also its name.
    pub destination: String,
    pub archive_aliases: Option<Vec<String>>,
}

impl Category {
    pub fn from_envelope(envelope: &Envelope) -> Option<Category> {
        if envelope.kind != CATEGORY_KIND {
            return None;
        }
        Category::from_value(&envelope.id, &envelope.value)
    }

    #[doc(hidden)]
    pub fn from_value(id: &str, value: &Json) -> Option<Category> {
        Some(Category {
            id: uuid(id)?,
            rule: uuid(value.get("rule")?.as_str()?)?,
            destination: value.get("destination")?.as_str()?.to_string(),
            archive_aliases: optional(value, "archiveAliases", strings)?,
        })
    }

    #[doc(hidden)]
    pub fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .set("rule", self.rule.as_str())
            .set("destination", self.destination.as_str())
            .maybe("archiveAliases", self.archive_aliases.clone())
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
    pub match_kind: CompanionMatch,
    /// `matchCase`: absent is false.
    pub match_case: bool,
}

impl CompanionFolder {
    /// A folder matched by its whole name, any case, shown in the library: how the defaults are.
    pub fn named(name: &str) -> CompanionFolder {
        CompanionFolder { name: name.to_string(), show_in_library: true, added_manually: None, match_kind: CompanionMatch::Name, match_case: false }
    }

    #[doc(hidden)]
    pub fn from_value(value: &Json) -> Option<CompanionFolder> {
        let match_kind = match optional(value, "match", Json::as_str)? {
            None | Some("name") => CompanionMatch::Name,
            Some("word") => CompanionMatch::Word,
            Some(_) => return None,
        };
        Some(CompanionFolder {
            name: value.get("name")?.as_str()?.to_string(),
            show_in_library: value.get("showInLibrary")?.as_bool()?,
            added_manually: optional(value, "addedManually", Json::as_bool)?,
            match_kind,
            match_case: optional(value, "matchCase", Json::as_bool)?.unwrap_or(false),
        })
    }

    /// As the apps encode it: the defaults (`match` `name`, `matchCase` false) left out.
    #[doc(hidden)]
    pub fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .set("name", self.name.as_str())
            .set("showInLibrary", self.show_in_library)
            .maybe("addedManually", self.added_manually)
            .maybe("match", (self.match_kind == CompanionMatch::Word).then_some("word"))
            .maybe("matchCase", self.match_case.then_some(true))
            .build()
    }
}

/// The companion folders the apps use when `collection.json` has no readable `companionFolders` (devices.md).
pub const DEFAULT_COMPANION_FOLDERS: [&str; 9] = ["Edits", "Edited", "RAW", "Originals", "Exports", "Export", "JPG", "JPEG", "Selects"];

/// `collection.json`'s companion folders, or the defaults (`DEFAULT_COMPANION_FOLDERS`, `CompanionFolder::named`) when
/// the file, or its `companionFolders`, is missing or can't be read.
pub fn companion_folders(collection: Option<&Envelope>) -> Vec<CompanionFolder> {
    collection
        .filter(|envelope| envelope.kind == COLLECTION_KIND)
        .and_then(|envelope| companion_folders_value(&envelope.value))
        .unwrap_or_else(|| DEFAULT_COMPANION_FOLDERS.iter().map(|name| CompanionFolder::named(name)).collect())
}

/// `companionFolders` in a `collection.json` value; None when it's missing or isn't a list.
#[doc(hidden)]
pub fn companion_folders_value(collection: &Json) -> Option<Vec<CompanionFolder>> {
    known_elements(collection.get("companionFolders")?, CompanionFolder::from_value)
}

/// Whether two IDs of settings files are the same file's: UUIDs, compared in any case.
pub fn same_id(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// A UUID (`library::is_valid_id`: 8-4-4-4-12 hex, either case), made uppercase as the apps write it.
fn uuid(text: &str) -> Option<String> {
    is_valid_id(text).then(|| text.to_ascii_uppercase())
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

/// The elements of a list this build understands; None when it isn't a list.
fn known_elements<T>(list: &Json, read: impl Fn(&Json) -> Option<T>) -> Option<Vec<T>> {
    Some(list.as_array()?.iter().filter_map(read).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0f8e2c3a-5b7d-4e1f-9a2b-3c4d5e6f7a8b";

    fn envelope(kind: &str, id: &str, value: Json) -> Envelope {
        Envelope::new(kind, id, 1, 0, "0123456789abcdef0123456789abcdef", value)
    }

    #[test]
    fn uuids_are_checked_and_made_uppercase() {
        assert_eq!(uuid(ID).as_deref(), Some("0F8E2C3A-5B7D-4E1F-9A2B-3C4D5E6F7A8B"));
        for bad in ["not a uuid", "0f8e2c3a5b7d4e1f9a2b3c4d5e6f7a8b", "0f8e2c3a-5b7d-4e1f-9a2b-3c4d5e6f7a8g", ""] {
            assert_eq!(uuid(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn readers_check_the_kind_and_carry_the_files_id() {
        let person = ObjectBuilder::new().set("name", "Ada").build();
        assert_eq!(Person::from_envelope(&envelope(PERSON_KIND, ID, person.clone())).unwrap().id, ID.to_ascii_uppercase());
        assert_eq!(Person::from_envelope(&envelope(CATEGORY_KIND, ID, person.clone())), None);
        assert_eq!(Person::from_envelope(&envelope(PERSON_KIND, "Ada", person)), None);
        let category = ObjectBuilder::new().set("rule", ID).set("destination", "Birds").build();
        assert_eq!(Category::from_envelope(&envelope(CATEGORY_KIND, ID, category.clone())).unwrap().destination, "Birds");
        assert_eq!(Category::from_envelope(&envelope(PERSON_KIND, ID, category)), None);
        let templates = ObjectBuilder::new().set("rules", Json::Array(vec![])).build();
        assert!(Templates::from_envelope(&envelope(TEMPLATES_KIND, "", templates.clone())).is_some());
        assert_eq!(Templates::from_envelope(&envelope(COLLECTION_KIND, "", templates)), None);
    }

    #[test]
    fn companion_folders_fall_back_to_the_defaults() {
        let names = |folders: Vec<CompanionFolder>| folders.into_iter().map(|f| f.name).collect::<Vec<_>>();
        assert_eq!(names(companion_folders(None)), DEFAULT_COMPANION_FOLDERS);
        let unreadable = envelope(COLLECTION_KIND, "", ObjectBuilder::new().set("companionFolders", "Edits").build());
        assert_eq!(names(companion_folders(Some(&unreadable))), DEFAULT_COMPANION_FOLDERS);
        let empty = envelope(COLLECTION_KIND, "", ObjectBuilder::new().set("companionFolders", Json::Array(vec![])).build());
        assert!(companion_folders(Some(&empty)).is_empty());
    }
}
