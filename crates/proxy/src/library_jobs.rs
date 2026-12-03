//! Finishes IntelliJ server responses that reference library sources on
//! worker threads. Extracting an entry inflates it from its archive and writes
//! it to disk; done on the server-output thread, every later server message
//! (diagnostics, completions, …) would queue behind it.
//!
//! Only responses are moved here: the editor matches them to requests by id,
//! so their order relative to other messages does not matter. Notifications
//! and server requests, which rarely carry library URIs, stay in order on the
//! output thread.

use std::{
    path::Path,
    sync::{mpsc, Arc, Mutex},
    thread,
};

use serde_json::Value;

use crate::{
    library_sources::{self, FetchClass},
    lsp_warn, navigation_links,
    output::Output,
};

/// Archives are locked individually, so workers extract from different
/// archives in parallel.
const WORKERS: usize = 2;

/// A server message whose library references still need rewriting.
pub struct Job {
    pub raw: Vec<u8>,
    pub message: Value,
    pub has_jar_uri: bool,
    pub has_nav_link: bool,
}

impl Job {
    /// Rewrite the message; the frame to send to the editor.
    pub fn finish(mut self, root: &Path, classes: Option<FetchClass>) -> Finished {
        let mut changed = false;
        if self.has_jar_uri {
            changed |= library_sources::materialize_in(&mut self.message, root, classes);
        }
        if self.has_nav_link {
            changed |= navigation_links::rewrite_in(&mut self.message, root, classes);
        }
        if changed {
            Finished::Value(self.message)
        } else {
            Finished::Raw(self.raw)
        }
    }
}

pub enum Finished {
    Raw(Vec<u8>),
    Value(Value),
}

#[derive(Clone)]
pub struct LibraryJobs {
    sender: mpsc::Sender<Job>,
}

impl LibraryJobs {
    /// `fetch_class` asks the server for a class file's stub source; it
    /// blocks, which is why only the workers use it.
    pub fn start(
        output: Output,
        root: &'static Path,
        fetch_class: impl Fn(&str) -> Option<String> + Clone + Send + 'static,
    ) -> Self {
        let (sender, receiver) = mpsc::channel::<Job>();
        let receiver = Arc::new(Mutex::new(receiver));
        for _ in 0..WORKERS {
            let receiver = Arc::clone(&receiver);
            let output = output.clone();
            let fetch_class = fetch_class.clone();
            let spawned = thread::Builder::new()
                .name("intellij-library".into())
                .spawn(move || loop {
                    let job = receiver.lock().unwrap().recv();
                    let Ok(job) = job else { break };
                    match job.finish(root, Some(&fetch_class)) {
                        Finished::Raw(raw) => output.send_raw(raw),
                        Finished::Value(message) => output.send_value(&message),
                    };
                });
            if let Err(error) = spawned {
                lsp_warn!("[library] cannot start a worker: {error}");
            }
        }
        Self { sender }
    }

    /// Queue `job`; it comes back if no worker is running.
    pub fn submit(&self, job: Job) -> Result<(), Job> {
        self.sender.send(job).map_err(|error| error.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxy_common::{encode_lsp, parse_lsp_content, LspReader};
    use serde_json::json;
    use std::{
        fs,
        io::{self, BufReader, Write},
        time::Duration,
    };

    /// A writer that hands every frame to a channel.
    struct ChannelWriter(mpsc::Sender<Vec<u8>>);

    impl Write for ChannelWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let _ = self.0.send(bytes.to_vec());
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[cfg(unix)]
    #[test]
    fn workers_rewrite_and_send_responses() {
        let dir = proxy_common::test_util::unique_temp_dir("library-jobs-test");
        let root: &'static Path = Box::leak(dir.join("cache").into_boxed_path());
        fs::create_dir_all(root).unwrap();
        let archive = dir.join("src.zip");
        let mut zip = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
        zip.start_file("a/A.java", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"class A {}").unwrap();
        zip.finish().unwrap();

        let (frames, received) = mpsc::channel();
        let jobs = LibraryJobs::start(
            Output::start_with_writer(ChannelWriter(frames)),
            root,
            |_| None,
        );
        let uri = format!("jar://{}!/a/A.java", archive.display());
        let message = json!({ "jsonrpc": "2.0", "id": 1, "result": { "uri": uri } });
        let raw = encode_lsp(&message).into_bytes();
        let job = Job {
            raw,
            message,
            has_jar_uri: true,
            has_nav_link: false,
        };
        assert!(jobs.submit(job).is_ok());

        let frame = received.recv_timeout(Duration::from_secs(5)).unwrap();
        let mut reader = LspReader::new(BufReader::new(frame.as_slice()));
        let response = parse_lsp_content(&reader.read_message().unwrap().unwrap()).unwrap();
        let file_uri = response["result"]["uri"].as_str().unwrap();
        let path = proxy_common::file_uri_to_path(file_uri).unwrap();
        assert!(path.starts_with(root));
        assert_eq!(fs::read_to_string(path).unwrap(), "class A {}");
        let _ = fs::remove_dir_all(&dir);
    }
}
