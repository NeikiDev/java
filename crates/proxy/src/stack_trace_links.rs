//! Clickable stack traces in Zed's debug console.
//!
//! Zed's debug console is an editor without a project, so it cannot open a
//! frame like `at dev.example.App.main(App.java:20)`: a file name alone is not
//! a link there, and Zed ignores the `source` and `line` of DAP `output`
//! events. A `zed://file/<path>:<line>` URL is clickable (cmd-click), so every
//! frame of a project file gets that URL appended, dimmed.
//!
//! The server knows which file a frame belongs to: `jetbrains.stackTrace.resolve`
//! takes the lines of a trace and returns the locations of each line. Frames
//! of libraries and the JDK resolve into archives (`jar:` URIs) and are left as
//! they are. Each class is resolved once; the answer, also a missing one, is
//! remembered for as long as the debug relay runs.

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
};

use percent_encoding::utf8_percent_encode;
use proxy_common::{file_uri_to_path, ZED_PATH_ENCODE_SET};
use serde_json::Value;

/// The server command that resolves stack trace lines to locations.
pub const RESOLVE_COMMAND: &str = "jetbrains.stackTrace.resolve";

/// Asks the server for the locations of the given stack trace lines: one
/// array of LSP locations per line, or `None` when the request failed.
pub type Resolve = Box<dyn Fn(&[&str]) -> Option<Vec<Value>> + Send + Sync>;

/// After this many failed requests in a row the server is not asked again,
/// so a server that does not answer does not hold up every output event.
const MAX_FAILURES: usize = 3;

/// Remembered classes; the cache starts over when it grows past this.
const MAX_KNOWN: usize = 4096;

pub struct StackTraceLinks {
    resolve: Resolve,
    /// Frame key → path of the project file, `None` for other frames.
    known: Mutex<HashMap<String, Option<String>>>,
    failures: AtomicUsize,
}

impl StackTraceLinks {
    pub fn new(resolve: Resolve) -> Self {
        Self {
            resolve,
            known: Mutex::new(HashMap::new()),
            failures: AtomicUsize::new(0),
        }
    }

    /// `output` with a link after each frame of a project file, or `None`
    /// when no frame got one.
    pub fn link(&self, output: &str) -> Option<String> {
        if cfg!(windows) {
            // `zed://file` URLs carry a Unix path; Zed would not open a drive path.
            return None;
        }
        let lines: Vec<&str> = output.split_inclusive('\n').collect();
        let frames: Vec<Option<Frame>> = lines.iter().map(|line| Frame::parse(line)).collect();
        if frames.iter().all(Option::is_none) {
            return None;
        }
        self.learn(frames.iter().flatten());

        let known = self.known.lock().unwrap();
        let mut linked = String::with_capacity(output.len() * 2);
        let mut changed = false;
        for (line, frame) in lines.iter().zip(&frames) {
            let path = frame
                .as_ref()
                .and_then(|frame| Some((frame, known.get(&frame.key)?.as_deref()?)));
            match path {
                Some((frame, path)) => {
                    push_linked_line(&mut linked, line, path, frame.line);
                    changed = true;
                }
                None => linked.push_str(line),
            }
        }
        changed.then_some(linked)
    }

    /// Ask the server about the frames whose class is not known yet.
    fn learn<'a>(&self, frames: impl Iterator<Item = &'a Frame<'a>>) {
        if self.failures.load(Ordering::Relaxed) >= MAX_FAILURES {
            return;
        }
        let mut unknown: Vec<&Frame> = Vec::new();
        {
            let known = self.known.lock().unwrap();
            for frame in frames {
                if !known.contains_key(&frame.key) && !unknown.iter().any(|f| f.key == frame.key) {
                    unknown.push(frame);
                }
            }
        }
        if unknown.is_empty() {
            return;
        }
        let lines: Vec<&str> = unknown.iter().map(|frame| frame.text).collect();
        let Some(results) = (self.resolve)(&lines) else {
            self.failures.fetch_add(1, Ordering::Relaxed);
            return;
        };
        self.failures.store(0, Ordering::Relaxed);
        let mut known = self.known.lock().unwrap();
        if known.len() + unknown.len() > MAX_KNOWN {
            known.clear();
        }
        for (index, frame) in unknown.iter().enumerate() {
            let locations = results.get(index).unwrap_or(&Value::Null);
            known.insert(frame.key.clone(), project_file(locations));
        }
    }
}

/// One `at …(File.java:12)` line of a stack trace.
struct Frame<'a> {
    /// The class and its file, which decide where every frame of it lives.
    key: String,
    /// The line without surrounding white space, as the server wants it.
    text: &'a str,
    /// The 1-based line number in the file.
    line: u32,
}

impl<'a> Frame<'a> {
    fn parse(line: &'a str) -> Option<Self> {
        let text = line.trim();
        let call = text.strip_prefix("at ")?.trim_start();
        let (method, location) = call.strip_suffix(')')?.split_once('(')?;
        let (file, number) = location.rsplit_once(':')?;
        let line = number.parse().ok()?;
        // `java.base/java.util.Objects.requireNonNull`, `app//dev.example.App.main`
        let method = method.rsplit_once('/').map_or(method, |(_, name)| name);
        let (class, _) = method.rsplit_once('.')?;
        if class.is_empty() || file.is_empty() {
            return None;
        }
        Some(Self {
            key: format!("{class}({file})"),
            text,
            line,
        })
    }
}

/// The path of the first location in a project file (`file://`).
fn project_file(locations: &Value) -> Option<String> {
    locations
        .as_array()?
        .iter()
        .filter_map(|location| location["uri"].as_str())
        .find_map(file_uri_to_path)
        .map(|path| path.to_string_lossy().into_owned())
}

/// `line` with ` zed://file/<path>:<number>` before its line break, dimmed;
/// the reset after it lets the console's own color take over again.
fn push_linked_line(out: &mut String, line: &str, path: &str, number: u32) {
    let content = line.trim_end_matches(['\r', '\n']);
    out.push_str(content);
    out.push_str(" \u{1b}[90mzed://file");
    out.extend(utf8_percent_encode(path, ZED_PATH_ENCODE_SET));
    out.push(':');
    out.push_str(&number.to_string());
    out.push_str("\u{1b}[0m");
    out.push_str(&line[content.len()..]);
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{atomic::AtomicUsize, Arc};

    fn location(uri: &str) -> Value {
        json!({ "uri": uri, "range": {
            "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } } })
    }

    /// A server that knows `App`, `Greeter` (project) and `Objects` (JDK),
    /// and counts the lines it is asked about.
    fn fake_server(asked: Arc<AtomicUsize>) -> StackTraceLinks {
        StackTraceLinks::new(Box::new(move |lines| {
            asked.fetch_add(lines.len(), Ordering::SeqCst);
            let results = lines
                .iter()
                .map(|line| {
                    if line.contains("demo.App.") {
                        json!([location("file:///Users/me/my%20app/src/App.java")])
                    } else if line.contains("Greeter") {
                        json!([location("file:///Users/me/my%20app/src/Greeter.java")])
                    } else if line.contains("Objects") {
                        json!([location(
                            "jar:///jdk/lib/src.zip!/java.base/java/util/Objects.java"
                        )])
                    } else {
                        json!([])
                    }
                })
                .collect();
            Some(results)
        }))
    }

    #[test]
    fn project_frames_get_a_link_and_other_lines_stay() {
        let links = fake_server(Arc::default());
        let output = "Exception in thread \"main\" java.lang.IllegalStateException: boom\n\
                      \tat dev.example.demo.App.main(App.java:20)\r\n\
                      \tat java.base/java.util.Objects.requireNonNull(Objects.java:259)\n\
                      \tat dev.example.demo.Unknown.run(Unknown.java:3)\n\
                      \t... 3 more\n";
        assert_eq!(
            links.link(output).unwrap(),
            "Exception in thread \"main\" java.lang.IllegalStateException: boom\n\
             \tat dev.example.demo.App.main(App.java:20) \u{1b}[90mzed://file/Users/me/my%20app/src/App.java:20\u{1b}[0m\r\n\
             \tat java.base/java.util.Objects.requireNonNull(Objects.java:259)\n\
             \tat dev.example.demo.Unknown.run(Unknown.java:3)\n\
             \t... 3 more\n"
        );
    }

    #[test]
    fn a_frame_without_line_break_is_linked() {
        let links = fake_server(Arc::default());
        assert_eq!(
            links.link("\tat dev.example.demo.Greeter.greet(Greeter.java:7)").unwrap(),
            "\tat dev.example.demo.Greeter.greet(Greeter.java:7) \u{1b}[90mzed://file/Users/me/my%20app/src/Greeter.java:7\u{1b}[0m"
        );
    }

    #[test]
    fn output_without_project_frames_is_unchanged() {
        let links = fake_server(Arc::default());
        assert_eq!(links.link("Started App in 1.2 seconds\n"), None);
        assert_eq!(
            links.link("\tat java.base/java.util.Objects.requireNonNull(Objects.java:259)\n"),
            None
        );
        assert_eq!(
            links.link("\tat jdk.internal.reflect.Method.invoke(Native Method)\n"),
            None
        );
        assert_eq!(
            links.link("\tat dev.example.demo.App.main(Unknown Source)\n"),
            None
        );
    }

    #[test]
    fn each_class_is_resolved_once() {
        let asked = Arc::new(AtomicUsize::new(0));
        let links = fake_server(Arc::clone(&asked));
        let output = "\tat dev.example.demo.App.main(App.java:20)\n\
                      \tat dev.example.demo.App.lambda$main$0(App.java:12)\n\
                      \tat java.base/java.util.Objects.requireNonNull(Objects.java:259)\n";
        assert!(links.link(output).is_some());
        assert!(links.link(output).is_some());
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn stops_asking_a_server_that_keeps_failing() {
        let asked = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&asked);
        let links = StackTraceLinks::new(Box::new(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            None
        }));
        for _ in 0..5 {
            assert_eq!(
                links.link("\tat dev.example.demo.App.main(App.java:20)\n"),
                None
            );
        }
        assert_eq!(asked.load(Ordering::SeqCst), MAX_FAILURES);
    }

    #[test]
    fn frames_are_parsed() {
        let frame = Frame::parse("\tat app//dev.example.App$Inner.run(App.java:42)\n").unwrap();
        assert_eq!(frame.key, "dev.example.App$Inner(App.java)");
        assert_eq!(frame.text, "at app//dev.example.App$Inner.run(App.java:42)");
        assert_eq!(frame.line, 42);
        assert!(Frame::parse("at main(App.java:1)").is_none());
        assert!(Frame::parse("Caused by: java.lang.RuntimeException: at x(A.java:1)").is_none());
        assert!(Frame::parse("\tat dev.example.App.run(App.java)").is_none());
    }
}
