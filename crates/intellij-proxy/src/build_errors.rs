//! The errors in the build tool's output of a failed project import.
//!
//! The server sends that output line by line (`intellij/importLog`), and the
//! line that says the import failed rarely names the cause. The cause is in
//! the lines before it:
//!
//! - Maven writes `[ERROR]` and `[FATAL]` lines. A problem in a POM ends
//!   with its place, `@ line 20, column 21`, sometimes with the file in
//!   front (`@ /p/pom.xml, line 12, column 5`). Without a file, the POM is
//!   the one of the project line above it,
//!   `The project g:a:1.0 (/p/pom.xml) has 1 error`.
//! - Gradle names the place as `Build file '/p/build.gradle' line: 12`
//!   (or `Settings file`), followed by what went wrong. Errors of Kotlin
//!   build scripts look like the compiler's,
//!   `e: file:///p/build.gradle.kts:12:5: Unresolved reference: x`.
//!
//! [`located`] finds the errors with a place, which become diagnostics on
//! the build file, and [`summary`] the first error lines, for the message.
//!
//! The output is the build tool's and may quote anything a project's build
//! files say. So a place only counts when it names a build file, and the
//! text taken from it is limited.

use std::collections::HashSet;

use proxy_common::file_uri_to_path;

use crate::message_text::cut;

/// The most diagnostics taken from one failed import.
const MAX_LOCATED: usize = 50;
/// The most characters of an error shown as a diagnostic.
const MAX_MESSAGE_CHARS: usize = 500;
/// Lines Maven adds to every failure, which say nothing about the cause.
const MAVEN_NOISE: &[&str] = &[
    "Re-run Maven",
    "re-run Maven",
    "For more information about the errors",
    "To see the full stack trace",
    "After correcting the problems",
    "mvn <args> -rf",
];
/// How Maven starts the line of an article about an error, and how it
/// refers to it behind the line that names the cause (` -> [Help 1]`).
const MAVEN_ARTICLE: &str = "[Help ";
const MAVEN_ARTICLE_REFERENCE: &str = "-> [Help ";
/// The file names a build tool reports errors in.
const BUILD_FILE_ENDINGS: &[&str] = &[".xml", ".gradle", ".gradle.kts"];
/// Gradle's headers of a failure; the text between them is the cause.
const GRADLE_HEADERS: &[&str] = &["* Where:", "* What went wrong:", "FAILURE:"];
/// The Gradle header after which no more of the cause follows.
const GRADLE_END: &str = "* Try:";
/// The most lines of Gradle's explanation joined into one message.
const MAX_GRADLE_MESSAGE_LINES: usize = 3;

/// An error at a line of a build file.
#[derive(Debug, PartialEq)]
pub struct Located {
    pub path: String,
    /// 0-based, as LSP counts.
    pub line: u32,
    pub message: String,
}

/// The errors of `lines` that name a file and a line, without repeats.
pub fn located(lines: &[String]) -> Vec<Located> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let mut project = None;
    for (index, line) in lines.iter().enumerate() {
        let text = without_level(line);
        if let Some(path) = maven_project(text) {
            project = Some(path.to_string());
            continue;
        }
        let error = maven_problem(text, project.as_deref())
            .or_else(|| gradle_place(lines, index, text))
            .or_else(|| kotlin_script_error(text));
        let Some(error) = error.filter(|error| names_build_file(&error.path)) else {
            continue;
        };
        if seen.insert((error.path.clone(), error.line, error.message.clone())) {
            found.push(error);
        }
        if found.len() == MAX_LOCATED {
            break;
        }
    }
    found
}

/// The first `max` error lines of `lines`, without Maven's level and its
/// hints that come with every failure.
pub fn summary(lines: &[String], max: usize) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let text = if is_maven_error(line) {
            maven_error_text(line)
        } else {
            gradle_cause(lines, index)
        };
        let Some(text) = text.filter(|text| !found.contains(text)) else {
            continue;
        };
        found.push(text);
        if found.len() == max {
            break;
        }
    }
    found
}

fn is_maven_error(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("[ERROR]") || line.starts_with("[FATAL]")
}

fn maven_error_text(line: &str) -> Option<String> {
    let text = without_article_reference(without_level(line));
    let is_noise =
        text.starts_with(MAVEN_ARTICLE) || MAVEN_NOISE.iter().any(|noise| text.contains(noise));
    (!text.is_empty() && !is_noise).then(|| text.to_string())
}

/// A line without the ` -> [Help 1]` Maven puts behind the cause.
fn without_article_reference(text: &str) -> &str {
    match text.rfind(MAVEN_ARTICLE_REFERENCE) {
        Some(start) if text.ends_with(']') => text[..start].trim_end(),
        _ => text,
    }
}

/// Gradle's cause, when `lines[index]` is the header that introduces it.
fn gradle_cause(lines: &[String], index: usize) -> Option<String> {
    if lines[index].trim() != "* What went wrong:" {
        return None;
    }
    gradle_message(lines, index + 1)
}

/// A line without the `[ERROR]` or `[FATAL]` Maven puts in front of it
/// (sometimes twice).
fn without_level(line: &str) -> &str {
    let mut text = line.trim();
    while let Some(rest) = text
        .strip_prefix("[ERROR]")
        .or_else(|| text.strip_prefix("[FATAL]"))
    {
        text = rest.trim_start();
    }
    text
}

/// The POM of `The project g:a:1.0 (/p/pom.xml) has 1 error`.
fn maven_project(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("The project ")?;
    let (project, _) = rest.split_once(" has ")?;
    let (_, path) = project.rsplit_once(" (")?;
    path.strip_suffix(')')
}

/// A problem in a POM, `<message> @ [<id>, ][<file>, ]line 20, column 21`.
/// `project` is the POM it belongs to when it names none.
fn maven_problem(text: &str, project: Option<&str>) -> Option<Located> {
    let (message, place) = text.rsplit_once(" @ ")?;
    let mut parts: Vec<&str> = place.split(", ").collect();
    let column = parts.pop()?;
    let line = parts.pop()?;
    column.strip_prefix("column ")?;
    let line = one_based(line.strip_prefix("line ")?)?;
    let path = parts.pop().filter(|part| is_path(part)).or(project)?;
    Some(Located {
        path: path.to_string(),
        line,
        message: cut(message.trim(), MAX_MESSAGE_CHARS),
    })
}

/// `Build file '/p/build.gradle' line: 12`, with the cause from the lines
/// after it.
fn gradle_place(lines: &[String], index: usize, text: &str) -> Option<Located> {
    let rest = text
        .strip_prefix("Build file '")
        .or_else(|| text.strip_prefix("Settings file '"))?;
    let (path, line) = rest.split_once("' line: ")?;
    let message =
        gradle_message(lines, index + 1).unwrap_or_else(|| "The build file has an error".into());
    Some(Located {
        path: path.to_string(),
        line: one_based(line)?,
        message: cut(&message, MAX_MESSAGE_CHARS),
    })
}

/// Gradle's explanation that starts at `lines[start]`: its next lines with
/// text, up to the hints (`* Try:`).
fn gradle_message(lines: &[String], start: usize) -> Option<String> {
    let mut parts = Vec::new();
    for line in lines.iter().skip(start) {
        let text = line.trim();
        if text == GRADLE_END || parts.len() == MAX_GRADLE_MESSAGE_LINES {
            break;
        }
        let is_header = GRADLE_HEADERS.contains(&text);
        if text.is_empty() || is_header {
            continue;
        }
        parts.push(text);
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// `e: file:///p/build.gradle.kts:12:5: Unresolved reference: x`, as the
/// Kotlin compiler reports an error in a build script.
fn kotlin_script_error(text: &str) -> Option<Located> {
    let rest = text.strip_prefix("e: ")?;
    let (file, place) = rest.split_once(".kts:")?;
    let mut parts = place.splitn(3, ':');
    let line = one_based(parts.next()?)?;
    parts.next()?;
    let message = parts.next()?.trim();
    Some(Located {
        path: script_path(&format!("{file}.kts"))?,
        line,
        message: cut(message, MAX_MESSAGE_CHARS),
    })
}

/// The path of a build script the Kotlin compiler names as a path or as a
/// `file://` URI.
fn script_path(file: &str) -> Option<String> {
    if !file.starts_with("file://") {
        return Some(file.to_string());
    }
    let path = file_uri_to_path(file)?;
    Some(path.to_string_lossy().into_owned())
}

/// A 1-based line number as LSP counts (from 0).
fn one_based(number: &str) -> Option<u32> {
    number.trim().parse::<u32>().ok()?.checked_sub(1)
}

/// Whether `path` has the name of a file a build tool reports errors in.
fn names_build_file(path: &str) -> bool {
    BUILD_FILE_ENDINGS
        .iter()
        .any(|ending| path.ends_with(ending))
}

/// Whether a part of Maven's place is a file rather than a project id.
fn is_path(part: &str) -> bool {
    part.ends_with(".xml") && (part.starts_with('/') || part.contains(":\\"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(str::to_string).collect()
    }

    fn error(path: &str, line: u32, message: &str) -> Located {
        Located {
            path: path.to_string(),
            line,
            message: message.to_string(),
        }
    }

    const MAVEN_MISSING_VERSION: &str = "\
[INFO] Scanning for projects...
[ERROR] [ERROR] Some problems were encountered while processing the POMs:
[ERROR] 'dependencies.dependency.version' for com.google.code.gson:gson:jar is missing. @ line 20, column 21
 @
[ERROR] The build could not read 1 project -> [Help 1]
[ERROR]
[ERROR]   The project dev.example:basic:1.0-SNAPSHOT (/p/pom.xml) has 1 error
[ERROR]     'dependencies.dependency.version' for com.google.code.gson:gson:jar is missing. @ line 20, column 21
[ERROR]
[ERROR] To see the full stack trace of the errors, re-run Maven with the -e switch.
[ERROR] Re-run Maven using the -X switch to enable full debug logging.
[ERROR] For more information about the errors and possible solutions, please read the following articles:
[ERROR] [Help 1] http://cwiki.apache.org/confluence/display/MAVEN/ProjectBuildingException";

    #[test]
    fn a_maven_problem_is_placed_in_the_pom_of_its_project() {
        assert_eq!(
            located(&lines(MAVEN_MISSING_VERSION)),
            [error(
                "/p/pom.xml",
                19,
                "'dependencies.dependency.version' for com.google.code.gson:gson:jar is missing."
            )]
        );
    }

    #[test]
    fn a_maven_problem_may_name_its_file() {
        let output = lines(
            "[ERROR] Malformed POM /p/a/pom.xml: Unrecognised tag: 'dependecy' @ /p/a/pom.xml, line 12, column 5\n\
             [FATAL] Non-resolvable parent POM for g:b:1.0: Could not find artifact g:parent:pom:2.0 @ g:b:1.0, /p/b/pom.xml, line 5, column 13",
        );
        assert_eq!(
            located(&output),
            [
                error(
                    "/p/a/pom.xml",
                    11,
                    "Malformed POM /p/a/pom.xml: Unrecognised tag: 'dependecy'"
                ),
                error(
                    "/p/b/pom.xml",
                    4,
                    "Non-resolvable parent POM for g:b:1.0: Could not find artifact g:parent:pom:2.0"
                ),
            ]
        );
    }

    #[test]
    fn a_maven_problem_without_a_file_or_project_is_not_placed() {
        let output = lines("[ERROR] 'version' is missing. @ line 3, column 1");
        assert!(located(&output).is_empty());
    }

    #[test]
    fn a_gradle_error_is_placed_with_what_went_wrong() {
        let output = lines(
            "FAILURE: Build failed with an exception.\n\n\
             * Where:\n\
             Build file '/p/build.gradle' line: 12\n\n\
             * What went wrong:\n\
             A problem occurred evaluating root project 'demo'.\n\
             > Could not find method implementatio() for arguments [x].\n\n\
             * Try:\n\
             > Run with --stacktrace option to get the stack trace.",
        );
        assert_eq!(
            located(&output),
            [error(
                "/p/build.gradle",
                11,
                "A problem occurred evaluating root project 'demo'. \
                 > Could not find method implementatio() for arguments [x]."
            )]
        );
        assert_eq!(
            summary(&output, 3),
            ["A problem occurred evaluating root project 'demo'. \
              > Could not find method implementatio() for arguments [x]."]
        );
    }

    #[test]
    fn a_gradle_settings_file_error_without_explanation_is_placed() {
        let output = lines("Settings file '/p/settings.gradle' line: 3");
        assert_eq!(
            located(&output),
            [error(
                "/p/settings.gradle",
                2,
                "The build file has an error"
            )]
        );
    }

    #[test]
    fn a_kotlin_build_script_error_is_placed() {
        let output = lines(
            "e: file:///p/build.gradle.kts:12:5: Unresolved reference: implementatio\n\
             e: /p/settings.gradle.kts:1:1: Expecting an element\n\
             e: file:///p/my%20app/build.gradle.kts:2:1: Unexpected tokens",
        );
        assert_eq!(
            located(&output),
            [
                error(
                    "/p/build.gradle.kts",
                    11,
                    "Unresolved reference: implementatio"
                ),
                error("/p/settings.gradle.kts", 0, "Expecting an element"),
                error("/p/my app/build.gradle.kts", 1, "Unexpected tokens"),
            ]
        );
    }

    #[test]
    fn only_build_files_are_placed() {
        let output = lines(
            "Build file '/home/me/.ssh/config' line: 1\n\
             [ERROR] The project g:a:1.0 (/p/notes.txt) has 1 error\n\
             [ERROR] 'version' is missing. @ line 3, column 1",
        );
        assert!(located(&output).is_empty());
    }

    #[test]
    fn long_messages_and_huge_line_numbers_are_limited() {
        let long = "x".repeat(2 * MAX_MESSAGE_CHARS);
        let output = lines(&format!(
            "[ERROR] {long} @ /p/pom.xml, line 3, column 1\n\
             Build file '/p/build.gradle' line: 99999999999"
        ));
        let found = located(&output);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].message.chars().count(), MAX_MESSAGE_CHARS + 1);
    }

    #[test]
    fn lines_without_a_place_are_not_placed() {
        let output = lines(
            "[INFO] Building basic 1.0\n\
             [ERROR] Failed to execute goal on project basic: Could not resolve dependencies\n\
             Build file 'x' line: none\n\
             e: something else\n\
             @ line 0, column 1",
        );
        assert!(located(&output).is_empty());
    }

    #[test]
    fn the_summary_has_the_first_error_lines_without_hints() {
        assert_eq!(
            summary(&lines(MAVEN_MISSING_VERSION), 3),
            [
                "Some problems were encountered while processing the POMs:",
                "'dependencies.dependency.version' for com.google.code.gson:gson:jar is missing. @ line 20, column 21",
                "The build could not read 1 project",
            ]
        );
    }

    #[test]
    fn the_summary_keeps_the_cause_maven_ends_with_an_article() {
        let output = lines(
            "[ERROR] Failed to execute goal on project basic: Could not resolve dependencies -> [Help 1]\n\
             [ERROR] -> [Help 1]\n\
             [ERROR] After correcting the problems, you can resume the build with the command\n\
             [ERROR]   mvn <args> -rf :basic\n\
             [ERROR] [Help 1] http://cwiki.apache.org/confluence/display/MAVEN/DependencyResolutionException",
        );
        assert_eq!(
            summary(&output, 3),
            ["Failed to execute goal on project basic: Could not resolve dependencies"]
        );
    }

    #[test]
    fn the_summary_stops_at_its_limit_and_skips_repeats() {
        let output = lines(
            "[ERROR] first\n[INFO] ok\n[ERROR] first\n[ERROR]   \n[ERROR] second\n[ERROR] third",
        );
        assert_eq!(summary(&output, 2), ["first", "second"]);
        assert!(summary(&lines("[INFO] all good"), 3).is_empty());
    }
}
