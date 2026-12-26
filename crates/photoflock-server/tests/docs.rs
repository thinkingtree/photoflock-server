//! The setup instructions name this version, so bumping it without them fails here. They then name an image that can't be
//! pulled until it's published: tag the version and publish its image right after a bump is merged.

use photoflock_server::VERSION;

/// Each version `text` names right after `marker`: digits and dots, without a suffix such as `-arm64`.
fn versions<'a>(text: &'a str, marker: &str) -> Vec<&'a str> {
    let named = text.split(marker).skip(1);
    named.map(|rest| rest.split(|c: char| !c.is_ascii_digit() && c != '.').next().unwrap().trim_end_matches('.')).collect()
}

#[test]
fn the_setup_instructions_name_this_version() {
    let readme = include_str!("../../../README.md");
    let compose = include_str!("../../../docker-compose.yml");
    let named = [
        ("README.md", readme, "\nVersion "),
        ("README.md", readme, "photoflock-server:"),
        ("README.md", readme, "git checkout v"),
        ("docker-compose.yml", compose, "photoflock-server:"),
    ];
    for (file, text, marker) in named {
        // `photoflock-server:` is also the compose file's service, which names no version.
        let named: Vec<_> = versions(text, marker).into_iter().filter(|v| !v.is_empty()).collect();
        assert!(!named.is_empty(), "{file} names no version after {marker:?}");
        assert!(named.iter().all(|v| *v == VERSION), "{file} names {named:?} after {marker:?}; this is {VERSION}");
    }
}
