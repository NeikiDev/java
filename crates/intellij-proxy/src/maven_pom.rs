//! Completion in Maven `pom.xml` files.
//!
//! intellij-server imports Maven projects but has no model of the POM: it
//! answers every request in a `pom.xml` with an empty result. The proxy
//! therefore answers completion itself, for the two things an XML schema
//! cannot know:
//!
//! - `groupId`, `artifactId` and `version` of a dependency, plugin or parent,
//!   from the artifacts in the local Maven repository (`~/.m2/repository`).
//!   Nothing is looked up on the network.
//! - property names after `${`, from the file's own `<properties>`.
//!
//! Element names and validation are left to an XML language server.

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    env, fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use serde_json::{json, Value};

use crate::{
    documents::{document_uri, is_lifecycle_notification, offset_at, track, Documents, TypedRange},
    incoming::Incoming,
    output::Output,
};

const POM_FILE: &str = "pom.xml";
/// The most items offered for one request.
const MAX_ITEMS: usize = 200;
/// The most repository directories read while looking for group ids.
const MAX_VISITED_DIRECTORIES: usize = 5000;
/// How long a look into the local repository is remembered. Completion asks
/// again on every keystroke, and finding the groups below a prefix reads up
/// to [`MAX_VISITED_DIRECTORIES`] directories; within this time the next
/// keystroke reads none. Artifacts Maven downloads meanwhile show up after it.
const LISTING_TTL: Duration = Duration::from_secs(30);
/// The most remembered directory listings and POM checks (each a path and
/// a few names, so a few MB at most).
const MAX_REMEMBERED: usize = 20_000;
/// The group Maven assumes for a plugin without a `groupId`.
const DEFAULT_PLUGIN_GROUP: &str = "org.apache.maven.plugins";
const BUILT_IN_PROPERTIES: &[&str] = &[
    "project.groupId",
    "project.artifactId",
    "project.version",
    "project.basedir",
    "project.build.directory",
];
/// LSP `CompletionItemKind`s.
const KIND_VARIABLE: u8 = 6;
const KIND_MODULE: u8 = 9;
const KIND_VALUE: u8 = 12;

pub struct MavenPom {
    output: Output,
    documents: Documents,
}

impl MavenPom {
    pub fn new(output: Output) -> Self {
        Self {
            output,
            documents: Documents::default(),
        }
    }

    /// Look at an editor message; returns whether the proxy answers it
    /// itself, so the server must not see it.
    pub fn handle(&self, incoming: &Incoming) -> bool {
        if !incoming.mentions(POM_FILE.as_bytes()) {
            return false;
        }
        let Some(message) = incoming.message() else {
            return false;
        };
        let Some(uri) = document_uri(message).filter(|uri| is_pom(uri)) else {
            return false;
        };
        let method = message.get("method").and_then(Value::as_str);
        if is_lifecycle_notification(method) {
            track(&mut self.documents.lock().unwrap(), uri, message);
            return false;
        }
        method == Some("textDocument/completion") && self.complete(uri, message)
    }

    fn complete(&self, uri: &str, message: &Value) -> bool {
        let Some(id) = message.get("id").cloned() else {
            return false;
        };
        let request = {
            let documents = self.documents.lock().unwrap();
            documents
                .get(uri)
                .and_then(|text| completion_request(text, message.pointer("/params/position")?))
        };
        let Some(request) = request else {
            return false;
        };
        self.output.respond_from_worker("maven-pom", id, move || {
            request.completion_list(local_repository().as_deref())
        })
    }
}

fn is_pom(uri: &str) -> bool {
    uri.rsplit('/').next() == Some(POM_FILE)
}

// --- What is being completed ---

#[derive(Clone, Debug, PartialEq, Eq)]
struct Candidate {
    label: String,
    /// Shown next to the label; empty for none.
    detail: String,
}

#[derive(Debug, PartialEq, Eq)]
enum Wanted {
    /// A property name after `${`, from these candidates.
    Property(Vec<Candidate>),
    GroupId,
    ArtifactId {
        group: String,
    },
    Version {
        group: String,
        artifact: String,
    },
}

#[derive(Debug, PartialEq, Eq)]
struct Request {
    wanted: Wanted,
    /// The text typed so far, which the chosen item replaces.
    typed: String,
    range: TypedRange,
    /// Text added after the chosen item (the `}` of a property reference).
    suffix: &'static str,
}

/// What a completion at `position` asks for; `None` where the proxy has
/// nothing to offer.
fn completion_request(text: &str, position: &Value) -> Option<Request> {
    let cursor = offset_at(text, position)?;
    let tags = tags(text);
    let path = open_elements(&tags, cursor)?;
    let element = *path.last()?;
    let content = &text[tags[element].end..cursor];
    // A `<` here is a comment or a tag that is still being typed.
    if content.contains('<') {
        return None;
    }
    let (wanted, typed, suffix) = match property_reference(content) {
        Some(typed) => {
            let candidates = property_candidates(text, &tags, element);
            let suffix = if text[cursor..].starts_with('}') {
                ""
            } else {
                "}"
            };
            (Wanted::Property(candidates), typed, suffix)
        }
        None => {
            let typed = content.trim_start();
            let wanted = wanted_coordinate(text, &tags, &path)?;
            (wanted, typed, "")
        }
    };
    if typed.contains(char::is_whitespace) {
        return None;
    }
    let line_start = text[..cursor].rfind('\n').map_or(0, |index| index + 1);
    Some(Request {
        wanted,
        typed: typed.to_string(),
        range: TypedRange::ending_at(position, &text[line_start..cursor], typed)?,
        suffix,
    })
}

/// The name typed after an unclosed `${`.
fn property_reference(content: &str) -> Option<&str> {
    let typed = &content[content.rfind("${")? + 2..];
    (!typed.contains('}')).then_some(typed)
}

/// The properties defined in the file's `<properties>` blocks with their
/// values, then Maven's built-in ones.
fn property_candidates(text: &str, tags: &[Tag], current: usize) -> Vec<Candidate> {
    let defined = tags
        .iter()
        .enumerate()
        .filter(|(_, tag)| tag.kind == TagKind::Open && tag.name == "properties")
        .flat_map(|(index, _)| child_values(text, tags, index, current))
        .map(|(name, value)| Candidate {
            label: name.to_string(),
            detail: value.to_string(),
        });
    let built_in = BUILT_IN_PROPERTIES.iter().map(|name| Candidate {
        label: name.to_string(),
        detail: String::new(),
    });
    defined.chain(built_in).collect()
}

/// The coordinate the innermost open element holds, with the sibling
/// coordinates it depends on. The project's own coordinates are not looked
/// up: they name what is being built, not something in the repository.
fn wanted_coordinate(text: &str, tags: &[Tag], path: &[usize]) -> Option<Wanted> {
    let [.., parent, element] = *path else {
        return None;
    };
    let block = tags[parent].name;
    if block == "project" {
        return None;
    }
    let siblings = child_values(text, tags, parent, element);
    let sibling = |name: &str| {
        siblings
            .iter()
            .find(|(sibling, value)| *sibling == name && !value.is_empty())
            .map(|(_, value)| value.to_string())
    };
    let group = || {
        sibling("groupId").or_else(|| (block == "plugin").then(|| DEFAULT_PLUGIN_GROUP.to_string()))
    };
    match tags[element].name {
        "groupId" => Some(Wanted::GroupId),
        "artifactId" => Some(Wanted::ArtifactId { group: group()? }),
        "version" => Some(Wanted::Version {
            group: group()?,
            artifact: sibling("artifactId")?,
        }),
        _ => None,
    }
}

// --- A tolerant look at the XML ---
//
// The file is read while it is being edited, so it is rarely well formed.
// Only tags are recognized; an element left open is closed by the end tag
// of one of its ancestors.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TagKind {
    Open,
    Close,
    SelfClosing,
}

#[derive(Debug, PartialEq, Eq)]
struct Tag<'a> {
    name: &'a str,
    kind: TagKind,
    /// Byte offsets of `<` and of the position after `>`.
    start: usize,
    end: usize,
}

/// Markup that is not an element: its start and what ends it.
const NON_ELEMENTS: &[(&str, &str)] = &[
    ("<!--", "-->"),
    ("<![CDATA[", "]]>"),
    ("<?", "?>"),
    ("<!", ">"),
];

fn tags(text: &str) -> Vec<Tag<'_>> {
    let mut tags = Vec::new();
    let mut position = 0;
    while let Some(found) = text[position..].find('<') {
        let start = position + found;
        let (tag, next) = tag_at(text, start);
        tags.extend(tag);
        position = next;
    }
    tags
}

/// The tag starting at the `<` at `start`, if it is a complete element tag,
/// and the offset to continue scanning from.
fn tag_at(text: &str, start: usize) -> (Option<Tag<'_>>, usize) {
    let rest = &text[start..];
    let non_element = NON_ELEMENTS
        .iter()
        .find(|(opening, _)| rest.starts_with(opening));
    if let Some((opening, closing)) = non_element {
        let length = rest[opening.len()..]
            .find(closing)
            .map_or(rest.len(), |index| opening.len() + index + closing.len());
        return (None, start + length);
    }
    let inner_end = rest[1..].find(['<', '>']).map(|index| index + 1);
    let Some(inner_end) = inner_end.filter(|index| rest[*index..].starts_with('>')) else {
        // A tag that is still being typed.
        return (None, start + 1);
    };
    let end = start + inner_end + 1;
    let inner = &rest[1..inner_end];
    let kind = if inner.starts_with('/') {
        TagKind::Close
    } else if inner.ends_with('/') {
        TagKind::SelfClosing
    } else {
        TagKind::Open
    };
    let name = inner
        .trim_matches('/')
        .split_whitespace()
        .next()
        .unwrap_or("");
    let tag = (!name.is_empty()).then_some(Tag {
        name,
        kind,
        start,
        end,
    });
    (tag, end)
}

/// Indexes of the elements open at `cursor`, outermost first; `None` when
/// the cursor is inside a tag.
fn open_elements(tags: &[Tag], cursor: usize) -> Option<Vec<usize>> {
    let mut open: Vec<usize> = Vec::new();
    for (index, tag) in tags.iter().enumerate() {
        if tag.start >= cursor {
            break;
        }
        if tag.end > cursor {
            return None;
        }
        match tag.kind {
            TagKind::Open => open.push(index),
            TagKind::SelfClosing => {}
            TagKind::Close => {
                if let Some(depth) = open.iter().rposition(|&open| tags[open].name == tag.name) {
                    open.truncate(depth);
                }
            }
        }
    }
    Some(open)
}

/// Name and trimmed text of the direct children of the element opened at
/// `parent` that hold only text. The element at `skip` (the one being
/// typed, which may not be closed yet) is left out.
fn child_values<'a>(
    text: &'a str,
    tags: &[Tag<'a>],
    parent: usize,
    skip: usize,
) -> Vec<(&'a str, &'a str)> {
    let mut open: Vec<&str> = Vec::new();
    let mut values = Vec::new();
    for (index, tag) in tags.iter().enumerate().skip(parent + 1) {
        if index == skip || tag.kind == TagKind::SelfClosing {
            continue;
        }
        if tag.kind == TagKind::Open {
            if let Some(value) = text_value(text, tags, index).filter(|_| open.is_empty()) {
                values.push((tag.name, value));
            }
            open.push(tag.name);
            continue;
        }
        match open.iter().rposition(|name| *name == tag.name) {
            Some(depth) => open.truncate(depth),
            None if tag.name == tags[parent].name => break,
            None => {}
        }
    }
    values
}

/// The trimmed text of the element opened at `index`, if it holds only text.
fn text_value<'a>(text: &'a str, tags: &[Tag<'a>], index: usize) -> Option<&'a str> {
    let (open, close) = (&tags[index], tags.get(index + 1)?);
    (close.kind == TagKind::Close && close.name == open.name)
        .then(|| text[open.end..close.start].trim())
}

// --- Answering from the local repository ---

impl Request {
    fn completion_list(&self, repository: Option<&Path>) -> Value {
        let (candidates, kind) = match (&self.wanted, repository) {
            (Wanted::Property(candidates), _) => (self.matching(candidates), KIND_VARIABLE),
            (Wanted::GroupId, Some(repository)) => {
                (unlabeled(groups(repository, &self.typed)), KIND_MODULE)
            }
            (Wanted::ArtifactId { group }, Some(repository)) => {
                let artifacts = group_directory(repository, group)
                    .map(|directory| artifacts(&directory))
                    .unwrap_or_default();
                (self.matching(&unlabeled(artifacts)), KIND_MODULE)
            }
            (Wanted::Version { group, artifact }, Some(repository)) => {
                let versions = artifact_directory(repository, group, artifact)
                    .map(|directory| versions(&directory))
                    .unwrap_or_default();
                (
                    self.matching(&unlabeled(newest_first(versions))),
                    KIND_VALUE,
                )
            }
            (_, None) => (Vec::new(), KIND_VALUE),
        };
        let items: Vec<Value> = candidates
            .iter()
            .take(MAX_ITEMS)
            .enumerate()
            .map(|(index, candidate)| self.completion_item(index, candidate, kind))
            .collect();
        // Always incomplete: the candidates depend on the typed text, so the
        // editor must ask again as the user types.
        json!({ "isIncomplete": true, "items": items })
    }

    /// The candidates containing the typed text; those starting with it
    /// come first, otherwise the given order is kept.
    fn matching(&self, candidates: &[Candidate]) -> Vec<Candidate> {
        let (starting, containing): (Vec<_>, Vec<_>) = candidates
            .iter()
            .filter(|candidate| candidate.label.contains(&self.typed))
            .partition(|candidate| candidate.label.starts_with(&self.typed));
        starting.into_iter().chain(containing).cloned().collect()
    }

    fn completion_item(&self, index: usize, candidate: &Candidate, kind: u8) -> Value {
        let mut item = json!({
            "label": candidate.label,
            "kind": kind,
            "sortText": format!("{index:04}"),
            "textEdit": {
                "range": self.range.to_lsp(),
                "newText": format!("{}{}", candidate.label, self.suffix),
            },
        });
        if !candidate.detail.is_empty() {
            item["detail"] = json!(candidate.detail);
        }
        item
    }
}

fn unlabeled(labels: Vec<String>) -> Vec<Candidate> {
    labels
        .into_iter()
        .map(|label| Candidate {
            label,
            detail: String::new(),
        })
        .collect()
}

/// `<localRepository>` of `~/.m2/settings.xml`, else `~/.m2/repository`.
fn local_repository() -> Option<PathBuf> {
    let home = PathBuf::from(env::var_os("HOME").or_else(|| env::var_os("USERPROFILE"))?);
    let maven_home = home.join(".m2");
    let configured = fs::read_to_string(maven_home.join("settings.xml"))
        .ok()
        .and_then(|settings| configured_repository(&settings, &home));
    Some(configured.unwrap_or_else(|| maven_home.join("repository")))
}

fn configured_repository(settings: &str, home: &Path) -> Option<PathBuf> {
    let tags = tags(settings);
    let index = tags
        .iter()
        .position(|tag| tag.kind == TagKind::Open && tag.name == "localRepository")?;
    let value = text_value(settings, &tags, index).filter(|value| !value.is_empty())?;
    Some(PathBuf::from(
        value.replace("${user.home}", &home.to_string_lossy()),
    ))
}

/// Whether `name` is one path segment of a coordinate. Coordinates come
/// from the document and become directory names, so nothing that could
/// leave the repository (`..`, separators) is accepted.
fn is_path_segment(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "._-".contains(character))
}

/// The directory of a group id (`org.example` is `org/example`).
fn group_directory(repository: &Path, group: &str) -> Option<PathBuf> {
    let mut directory = repository.to_path_buf();
    for segment in group.split('.') {
        if !is_path_segment(segment) {
            return None;
        }
        directory.push(segment);
    }
    Some(directory)
}

fn artifact_directory(repository: &Path, group: &str, artifact: &str) -> Option<PathBuf> {
    is_path_segment(artifact).then_some(group_directory(repository, group)?.join(artifact))
}

/// Answers about the file system, each remembered for [`LISTING_TTL`].
struct Remembered<T> {
    entries: OnceLock<Mutex<HashMap<PathBuf, (Instant, T)>>>,
}

impl<T: Clone> Remembered<T> {
    const fn new() -> Self {
        Self {
            entries: OnceLock::new(),
        }
    }

    fn get_or(&self, path: &Path, compute: impl FnOnce(&Path) -> T) -> T {
        let entries = self.entries.get_or_init(Default::default);
        let now = Instant::now();
        if let Some((at, value)) = entries.lock().unwrap().get(path) {
            if now.duration_since(*at) < LISTING_TTL {
                return value.clone();
            }
        }
        // Computed without the lock: other requests read other directories
        // meanwhile.
        let value = compute(path);
        let mut entries = entries.lock().unwrap();
        if entries.len() >= MAX_REMEMBERED {
            entries.retain(|_, (at, _)| now.duration_since(*at) < LISTING_TTL);
            if entries.len() >= MAX_REMEMBERED {
                entries.clear();
            }
        }
        entries.insert(path.to_path_buf(), (now, value.clone()));
        value
    }
}

/// Names of the directories in `directory`, sorted.
fn subdirectories(directory: &Path) -> Vec<String> {
    static LISTINGS: Remembered<Vec<String>> = Remembered::new();
    LISTINGS.get_or(directory, read_subdirectories)
}

fn read_subdirectories(directory: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

/// Whether `directory`, taken as an artifact, has a POM for `version`
/// (`<artifact>/<version>/<artifact>-<version>.pom`).
fn holds_pom(directory: &Path, version: &str) -> bool {
    static POMS: Remembered<bool> = Remembered::new();
    let artifact = directory.file_name().and_then(|name| name.to_str());
    artifact.is_some_and(|artifact| {
        let pom = directory
            .join(version)
            .join(format!("{artifact}-{version}.pom"));
        POMS.get_or(&pom, Path::is_file)
    })
}

/// The versions of the artifact stored in `directory`.
fn versions(directory: &Path) -> Vec<String> {
    subdirectories(directory)
        .into_iter()
        .filter(|version| holds_pom(directory, version))
        .collect()
}

/// The artifacts of the group stored in `directory`.
fn artifacts(directory: &Path) -> Vec<String> {
    subdirectories(directory)
        .into_iter()
        .filter(|artifact| !versions(&directory.join(artifact)).is_empty())
        .collect()
}

/// Newest first: numbers compare numerically, and a release comes before
/// its qualified builds (`4.2.0` before `4.2.0-RC1`).
fn newest_first(mut versions: Vec<String>) -> Vec<String> {
    fn order(version: &str) -> (Vec<u64>, bool, &str) {
        let (numbers, qualifier) = version.split_once('-').unwrap_or((version, ""));
        let numbers = numbers
            .split('.')
            .map(|number| number.parse().unwrap_or(0))
            .collect();
        (numbers, qualifier.is_empty(), qualifier)
    }
    versions.sort_by(|a, b| order(b).cmp(&order(a)));
    versions
}

/// The group ids in the repository that start with `typed`, sorted. A group
/// is a directory that contains at least one artifact. The search goes
/// breadth first and stops after [`MAX_VISITED_DIRECTORIES`], so a large
/// repository yields its shallow groups.
fn groups(repository: &Path, typed: &str) -> Vec<String> {
    let (parent, partial) = typed.rsplit_once('.').unwrap_or(("", typed));
    let start = if parent.is_empty() {
        Some(repository.to_path_buf())
    } else {
        group_directory(repository, parent)
    };
    let Some(start) = start else {
        return Vec::new();
    };
    let prefix = if parent.is_empty() {
        String::new()
    } else {
        format!("{parent}.")
    };
    let mut queue: VecDeque<(PathBuf, String)> = subdirectories(&start)
        .into_iter()
        .filter(|name| name.starts_with(partial))
        .map(|name| (start.join(&name), format!("{prefix}{name}")))
        .collect();
    let mut groups = BTreeSet::new();
    let mut visited = 0;
    while let Some((directory, name)) = queue.pop_front() {
        visited += 1;
        if visited > MAX_VISITED_DIRECTORIES || groups.len() >= MAX_ITEMS {
            break;
        }
        let children = subdirectories(&directory);
        if children.iter().any(|child| holds_pom(&directory, child)) {
            groups.extend(name.rsplit_once('.').map(|(group, _)| group.to_string()));
            continue;
        }
        queue.extend(
            children
                .into_iter()
                .map(|child| (directory.join(&child), format!("{name}.{child}"))),
        );
    }
    groups.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::position;
    use proxy_common::test_util::unique_temp_dir;

    const POM: &str = r#"<?xml version="1.0"?>
<project xmlns="http://maven.apache.org/POM/4.0.0">
    <groupId>dev.example</groupId>
    <properties>
        <java.version>21</java.version>
        <!-- <hidden>1</hidden> -->
        <gson.version>2.13.1</gson.version>
    </properties>
    <dependencies>
        <dependency>
            <groupId>com.google.code.gson</groupId>
            <artifactId>gs</artifactId>
            <version>${gson.v</version>
            <exclusions>
                <exclusion>
                    <groupId>org.other</groupId>
                    <artifactId>other</artifactId>
                </exclusion>
            </exclusions>
        </dependency>
        <dependency>
            <groupId>org.spr
            <artifactId>spring-core</artifactId>
        </dependency>
    </dependencies>
    <build>
        <plugins>
            <plugin>
                <artifactId>maven-
            </plugin>
        </plugins>
    </build>
</project>
"#;

    /// The request for a completion right after `marker` in [`POM`].
    fn request_after(marker: &str) -> Option<Request> {
        let offset = POM.find(marker).unwrap() + marker.len();
        let line = POM[..offset].matches('\n').count() as u64;
        let line_start = POM[..offset].rfind('\n').map_or(0, |index| index + 1);
        let character = POM[line_start..offset].encode_utf16().count() as u64;
        completion_request(POM, &position(line, character))
    }

    /// A repository holding the POM of each `group:artifact:version`.
    fn repository_with(label: &str, coordinates: &[&str]) -> PathBuf {
        let repository = unique_temp_dir(label);
        for coordinate in coordinates {
            let [group, artifact, version] = coordinate.split(':').collect::<Vec<_>>()[..] else {
                panic!("bad coordinate {coordinate}");
            };
            let directory = group_directory(&repository, group)
                .unwrap()
                .join(artifact)
                .join(version);
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join(format!("{artifact}-{version}.pom")), "").unwrap();
        }
        repository
    }

    fn labels(list: &Value) -> Vec<&str> {
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["label"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn repository_answers_are_remembered_between_keystrokes() {
        let remembered = Remembered::<usize>::new();
        let reads = std::cell::Cell::new(0);
        let read = |_: &Path| {
            reads.set(reads.get() + 1);
            7
        };
        for _ in 0..3 {
            assert_eq!(remembered.get_or(Path::new("/r/org"), read), 7);
        }
        assert_eq!(reads.get(), 1);
        remembered.get_or(Path::new("/r/com"), read);
        assert_eq!(reads.get(), 2);
    }

    #[test]
    fn only_pom_files_are_handled() {
        assert!(is_pom("file:///p/pom.xml"));
        assert!(is_pom("file:///p/module/pom.xml"));
        assert!(!is_pom("file:///p/my-pom.xml"));
        assert!(!is_pom("file:///p/pom.xml.bak"));
        assert!(!is_pom("file:///p/beans.xml"));
    }

    #[test]
    fn tags_skip_comments_and_unfinished_tags() {
        let text = "<a x=\"1\"><!-- <b> --><c/><![CDATA[<d>]]><e</a>";
        let found: Vec<(&str, TagKind)> =
            tags(text).iter().map(|tag| (tag.name, tag.kind)).collect();
        assert_eq!(
            found,
            [
                ("a", TagKind::Open),
                ("c", TagKind::SelfClosing),
                ("a", TagKind::Close)
            ]
        );
    }

    #[test]
    fn coordinates_know_their_siblings() {
        let artifact = request_after("<artifactId>gs").unwrap();
        assert_eq!(
            artifact.wanted,
            Wanted::ArtifactId {
                group: "com.google.code.gson".into()
            }
        );
        assert_eq!(artifact.typed, "gs");
        assert_eq!(
            artifact.range,
            TypedRange {
                line: 11,
                start: 24,
                end: 26
            }
        );

        // An element that is not closed yet does not hide what follows it.
        let group = request_after("<groupId>org.spr").unwrap();
        assert_eq!(
            (group.wanted, group.typed.as_str()),
            (Wanted::GroupId, "org.spr")
        );

        // Nested blocks have their own coordinates.
        assert_eq!(
            request_after("<artifactId>oth").unwrap().wanted,
            Wanted::ArtifactId {
                group: "org.other".into()
            }
        );
    }

    #[test]
    fn plugins_default_to_the_maven_plugin_group() {
        assert_eq!(
            request_after("<artifactId>maven-").unwrap().wanted,
            Wanted::ArtifactId {
                group: DEFAULT_PLUGIN_GROUP.into()
            }
        );
    }

    #[test]
    fn nothing_is_offered_outside_coordinates() {
        // The project's own coordinates, other elements, tags and comments.
        assert_eq!(request_after("<groupId>dev.ex"), None);
        assert_eq!(request_after("<java.version>2"), None);
        assert_eq!(request_after("<depend"), None);
        assert_eq!(request_after("<!-- <hidden>1"), None);
        assert_eq!(request_after("<dependencies>\n   "), None);
    }

    #[test]
    fn property_references_complete_from_the_properties_block() {
        let request = request_after("${gson.v").unwrap();
        assert_eq!(request.typed, "gson.v");
        // `</version>` follows, so the brace is added.
        assert_eq!(request.suffix, "}");
        let list = request.completion_list(None);
        assert_eq!(labels(&list), ["gson.version"]);
        assert_eq!(list["items"][0]["detail"], json!("2.13.1"));
        assert_eq!(
            list["items"][0]["textEdit"],
            json!({
                "range": { "start": position(12, 23), "end": position(12, 29) },
                "newText": "gson.version}"
            })
        );

        let Wanted::Property(candidates) = request.wanted else {
            panic!("not a property request");
        };
        let names: Vec<&str> = candidates.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(names[..2], ["java.version", "gson.version"]);
        assert!(names.contains(&"project.version"));
        assert!(!names.contains(&"hidden"));
    }

    #[test]
    fn an_existing_closing_brace_is_kept() {
        let text = "<project><dependency><version>${a}</version></dependency></project>";
        let request = completion_request(text, &position(0, 33)).unwrap();
        assert_eq!((request.typed.as_str(), request.suffix), ("a", ""));
    }

    #[test]
    fn groups_artifacts_and_versions_come_from_the_repository() {
        let repository = repository_with(
            "maven-pom-repository",
            &[
                "org.springframework:spring-core:7.0.1",
                "org.springframework.boot:spring-boot:4.2.0",
                "org.springframework.boot:spring-boot:4.2.0-RC1",
                "org.springframework.boot:spring-boot:4.10.0",
                "org.springframework.boot:spring-boot-starter:4.2.0",
                "org.slf4j:slf4j-api:2.0.17",
                "junit:junit:4.13.2",
            ],
        );
        // A directory without a POM is not a version.
        fs::create_dir_all(repository.join("org/springframework/boot/spring-boot/unknown"))
            .unwrap();

        assert_eq!(
            groups(&repository, "org.spr"),
            ["org.springframework", "org.springframework.boot"]
        );
        assert_eq!(
            groups(&repository, "org.springframework.b"),
            ["org.springframework.boot"]
        );
        assert_eq!(
            groups(&repository, ""),
            [
                "junit",
                "org.slf4j",
                "org.springframework",
                "org.springframework.boot"
            ]
        );
        assert!(groups(&repository, "../").is_empty());

        let boot = group_directory(&repository, "org.springframework.boot").unwrap();
        assert_eq!(artifacts(&boot), ["spring-boot", "spring-boot-starter"]);
        assert_eq!(
            newest_first(versions(&boot.join("spring-boot"))),
            ["4.10.0", "4.2.0", "4.2.0-RC1"]
        );
        fs::remove_dir_all(repository).unwrap();
    }

    #[test]
    fn typed_text_filters_and_ranks_repository_items() {
        let repository = repository_with(
            "maven-pom-items",
            &[
                "com.google.code.gson:gson:2.13.1",
                "com.google.code.gson:gson:2.12.0",
                "com.google.code.gson:not-gson:1.0",
                "com.google.code.gson:other:1.0",
            ],
        );
        let artifact = request_after("<artifactId>gs").unwrap();
        let list = artifact.completion_list(Some(&repository));
        assert_eq!(list["isIncomplete"], json!(true));
        assert_eq!(labels(&list), ["gson", "not-gson"]);
        assert_eq!(list["items"][1]["sortText"], json!("0001"));

        let version = Request {
            wanted: Wanted::Version {
                group: "com.google.code.gson".into(),
                artifact: "gson".into(),
            },
            typed: "2.".into(),
            ..artifact
        };
        assert_eq!(
            labels(&version.completion_list(Some(&repository))),
            ["2.13.1", "2.12.0"]
        );
        // Without a repository there is nothing to offer.
        assert!(labels(&version.completion_list(None)).is_empty());
        fs::remove_dir_all(repository).unwrap();
    }

    #[test]
    fn coordinates_cannot_leave_the_repository() {
        let repository = Path::new("/repository");
        assert_eq!(group_directory(repository, "org..example"), None);
        assert_eq!(group_directory(repository, "org/../../etc"), None);
        assert_eq!(artifact_directory(repository, "org.example", ".."), None);
        assert_eq!(artifact_directory(repository, "org.example", "a/b"), None);
        assert_eq!(
            artifact_directory(repository, "org.example", "lib"),
            Some(PathBuf::from("/repository/org/example/lib"))
        );
    }

    #[test]
    fn settings_can_move_the_repository() {
        let home = Path::new("/home/me");
        assert_eq!(
            configured_repository(
                "<settings><localRepository>${user.home}/repo</localRepository></settings>",
                home
            ),
            Some(PathBuf::from("/home/me/repo"))
        );
        assert_eq!(
            configured_repository(
                "<settings><!-- <localRepository>/x</localRepository> --></settings>",
                home
            ),
            None
        );
    }

    #[test]
    fn a_completion_in_an_open_pom_is_answered_by_the_proxy() {
        use crate::tcp::connected_streams;
        use proxy_common::{encode_lsp, parse_lsp_content, LspReader};

        let uri = "file:///p/pom.xml";
        let (to_editor, editor) = connected_streams();
        let output = Output::start_with_writer(to_editor);
        let maven = MavenPom::new(output.clone());
        let editor_sends =
            |message: Value| maven.handle(&Incoming::new(encode_lsp(&message).as_bytes()));
        let completion_after = |marker: &str| {
            let offset = POM.find(marker).unwrap() + marker.len();
            let position = crate::documents::position_at(POM, offset);
            json!({
                "jsonrpc": "2.0", "id": 3, "method": "textDocument/completion",
                "params": { "textDocument": { "uri": uri }, "position": position }
            })
        };

        // Not open yet: the server answers.
        assert!(!editor_sends(completion_after("${gson.v")));
        assert!(!editor_sends(json!({
            "jsonrpc": "2.0", "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": uri, "text": POM } }
        })));
        // Element names are not the proxy's business.
        assert!(!editor_sends(completion_after("<depend")));
        assert!(editor_sends(completion_after("${gson.v")));

        let frame = LspReader::new(editor).read_message().unwrap().unwrap();
        let response = parse_lsp_content(&frame).unwrap();
        assert_eq!(response["id"], json!(3));
        assert_eq!(labels(&response["result"]), ["gson.version"]);
        output.shutdown();
    }
}
