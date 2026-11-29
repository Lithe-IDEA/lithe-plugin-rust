//! rust-analyzer runnables connected to the host Run window.

use lithe_plugin_sdk::{
    Backend, BackendHandle, Cancellation, Context, FunctionError, Subscription, WorkspaceContext,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const COLLECT: &str = "rust.collectActions";
const INVOKE: &str = "rust.runAction";
const RERUN: &str = "rust.rerun";

pub struct Runs {
    handle: BackendHandle,
    stop: Cancellation,
    worker: Mutex<Option<JoinHandle<()>>>,
    bindings: Mutex<HashMap<String, (u64, Subscription)>>,
    analysis_ready: Mutex<HashSet<(String, u64)>>,
    progress_ready: Mutex<HashSet<(String, u64)>>,
}

// The desktop presents its translated editor-action failure; no plugin UI text is returned.
fn invalid() -> FunctionError {
    FunctionError::internal("rust.run.invalidTarget")
}

fn safe_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains(['\\', ':'])
        && !path.chars().any(char::is_control)
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

fn workspace(context: &Context) -> Result<std::path::PathBuf, FunctionError> {
    let reference = context.workspace_context().ok_or_else(invalid)?;
    let full = context.host().workspace().get_context(reference)?;
    if full["authority"]["kind"] != "local" {
        return Err(invalid());
    }
    let folders = full["folders"]
        .as_array()
        .filter(|folders| folders.len() == 1)
        .ok_or_else(invalid)?;
    let root = folders[0]["path"].as_str().ok_or_else(invalid)?;
    Ok(std::path::PathBuf::from(root))
}

/// Ask the already-running semantic service. No scan, Cargo process or user
/// code runs during collection, including for macro-generated test functions.
fn query(path: &str, context: &Context) -> Result<Vec<Value>, FunctionError> {
    if !safe_path(path) {
        return Err(invalid());
    }
    let reference = context.workspace_context().ok_or_else(invalid)?;
    let root = workspace(context)?;
    let uri = url::Url::from_file_path(root.join(path)).map_err(|_| invalid())?;
    let answer = match context.host().request(
        "lithe/host/languageServer/request",
        json!({
            "context": reference.to_value(), "serverID": "rust", "method": "experimental/runnables",
            "params": {"textDocument": {"uri": uri.as_str()}}, "timeoutMilliseconds": 3500
        }),
    ) {
        Ok(answer) => answer,
        Err(error) if error.code() == "plugin.host.languageServerUnavailable" => return Ok(vec![]),
        // A concurrent edit or workspace load can cancel an otherwise valid
        // semantic read. Completion notifications refresh the initial result;
        // edits already trigger collection. Other upstream failures propagate.
        Err(error) if analysis_pending(&error) => return Ok(vec![]),
        Err(error) => return Err(error.into()),
    };
    if answer["value"].is_null() {
        return Ok(vec![]);
    }
    let values = answer["value"].as_array().ok_or_else(invalid)?;
    Ok(values
        .iter()
        .filter(|value| {
            value["location"]["targetUri"]
                .as_str()
                .is_some_and(|uri| same_file(uri, &root.join(path)))
        })
        .filter(|value| value["kind"] == "cargo" && value["args"]["overrideCargo"].is_null())
        .take(1000)
        .cloned()
        .collect())
}

fn analysis_pending(error: &lithe_plugin_sdk::SdkError) -> bool {
    error.code() == "plugin.host.languageServerError"
        && error
            .details()
            .and_then(|details| details.get("code"))
            .and_then(Value::as_i64)
            .is_some_and(|code| matches!(code, -32801 | -32802))
}

/// Compare native file identities after URL decoding and filesystem resolution.
/// This handles drive casing, verbatim prefixes, spaces, Unicode and symlinks
/// without treating a similarly named file outside the workspace as this file.
fn same_file(uri: &str, file: &std::path::Path) -> bool {
    let Ok(uri) = url::Url::parse(uri) else {
        return false;
    };
    if uri.query().is_some() || uri.fragment().is_some() {
        return false;
    }
    let Ok(path) = uri.to_file_path() else {
        return false;
    };
    matches!((crate::paths::resolve(&path), crate::paths::resolve(file)),
        (Some(left), Some(right)) if left == right)
}

fn collect(params: Value, context: &Context) -> Result<Value, FunctionError> {
    context.check_cancelled()?;
    let path = params["document"]["path"].as_str().ok_or_else(invalid)?;
    let values = query(path, context)?;
    let source = params["text"].as_str().ok_or_else(invalid)?;
    let actions: Vec<_> = values.iter().enumerate().filter_map(|(index, runnable)| {
        let range = &runnable["location"]["targetSelectionRange"];
        if !valid_range(source, range) { return None; }
        let line = range["start"]["line"].as_u64()? + 1;
        let column = range["start"]["character"].as_u64()? + 1;
        let label = runnable["label"].as_str().unwrap_or("Cargo");
        let test = runnable["args"]["cargoArgs"][0] == "test";
        let exact = runnable["args"]["executableArgs"].as_array().is_some_and(|args| args.iter().any(|arg| arg == "--exact"));
        Some(json!({"id": format!("rust-{index}"), "title": label.chars().filter(|c| !c.is_control()).take(200).collect::<String>(),
            "icon": if test { if exact {"test"} else {"run-all"} } else {"run"},
            "range": {"start": {"line": line, "column": column}, "end": {"line": line, "column": column}},
            "invoke": {"functionID": INVOKE, "params": {"path": path, "label": label, "location": runnable["location"]}}}))
    }).collect();
    Ok(json!({"actions": actions}))
}

fn valid_range(source: &str, range: &Value) -> bool {
    let valid = |position: &Value| -> Option<(u64, u64)> {
        let row = position["line"].as_u64()?;
        let column = position["character"].as_u64()?;
        let line = source
            .split('\n')
            .nth(usize::try_from(row).ok()?)?
            .trim_end_matches('\r');
        let mut utf16 = 0;
        for ch in line.chars() {
            if utf16 == column {
                return Some((row, column));
            }
            utf16 += ch.len_utf16() as u64;
        }
        (utf16 == column).then_some((row, column))
    };
    matches!((valid(&range["start"]), valid(&range["end"])), (Some(start), Some(end)) if start <= end)
}

fn invoke(params: Value, context: &Context) -> Result<Value, FunctionError> {
    context.check_cancelled()?;
    let reference = context.workspace_context().ok_or_else(invalid)?;
    let host = context.host();
    let snapshot = host
        .documents()
        .get_snapshot(reference, json!({"documentID": params["documentID"]}))?;
    let data = &params["data"];
    if snapshot["document"]["version"] != params["expectedVersion"]
        || snapshot["document"]["path"] != data["path"]
    {
        return Err(invalid());
    }
    let path = data["path"].as_str().ok_or_else(invalid)?;
    let runnable = query(path, context)?
        .into_iter()
        .find(|value| value["label"] == data["label"] && value["location"] == data["location"])
        .ok_or_else(invalid)?;
    let root = workspace(context)?;
    let process = process(&root, &runnable)?;
    host.request("lithe/host/documents/save", json!({"context": reference.to_value(), "documentID": params["documentID"], "expectedVersion": params["expectedVersion"]}))?;
    context.check_cancelled()?;
    Ok(host.request("lithe/host/run/start", json!({"context": reference.to_value(),
        "label": runnable["label"].as_str().unwrap_or("Cargo").chars().filter(|c| !c.is_control()).take(256).collect::<String>(), "process": process, "rerun": {"function": RERUN, "data": data}}))?)
}

/// Preserve rust-analyzer's package/target/features/filter flags. The host
/// resolves the selected Cargo toolchain; absolute/outside working directories
/// and shell overrides cannot change that authority.
fn process(root: &std::path::Path, runnable: &Value) -> Result<Value, FunctionError> {
    let args = &runnable["args"];
    let root = crate::paths::resolve(root).ok_or_else(invalid)?;
    let cwd = crate::paths::resolve(std::path::Path::new(
        args["cwd"].as_str().ok_or_else(invalid)?,
    ))
    .filter(|path| path.is_dir())
    .ok_or_else(invalid)?;
    let relative = cwd.strip_prefix(&root).map_err(|_| invalid())?;
    if relative
        .components()
        .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return Err(invalid());
    }
    let directory = relative.to_str().ok_or_else(invalid)?.replace('\\', "/");
    fn strings(value: &Value) -> Result<Vec<Value>, FunctionError> {
        value
            .as_array()
            .filter(|args| {
                args.len() <= 1000
                    && args
                        .iter()
                        .all(|arg| arg.as_str().is_some_and(|s| !s.contains('\0')))
            })
            .cloned()
            .ok_or_else(invalid)
    }
    let mut arguments = strings(&args["cargoArgs"])?;
    if !args["cargoExtraArgs"].is_null() {
        arguments.extend(strings(&args["cargoExtraArgs"])?);
    }
    let executable = strings(&args["executableArgs"])?;
    if !executable.is_empty() {
        arguments.push(json!("--"));
        arguments.extend(executable);
    }
    let environment = args
        .get("environment")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if !environment
        .as_object()
        .is_some_and(|env| env.values().all(Value::is_string))
    {
        return Err(invalid());
    }
    Ok(
        json!({"executable": {"kind": "tool", "tool": "cargo"}, "arguments": arguments,
        "workingDirectory": if directory.is_empty() {"."} else {&directory}, "environment": environment}),
    )
}

fn rerun(data: Value, context: &Context) -> Result<Value, FunctionError> {
    let reference = context.workspace_context().ok_or_else(invalid)?;
    let documents = context.host().documents().list(reference)?;
    let document = documents["documents"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|doc| doc["path"] == data["path"])
        .ok_or_else(invalid)?;
    invoke(
        json!({"documentID": document["documentID"], "expectedVersion": document["version"], "data": data}),
        context,
    )
}

impl Runs {
    pub fn register(backend: &mut Backend) -> Result<Arc<Self>, FunctionError> {
        let runs = Arc::new(Self {
            handle: backend.handle(),
            stop: Cancellation::new(),
            worker: Mutex::new(None),
            bindings: Mutex::new(HashMap::new()),
            analysis_ready: Mutex::new(HashSet::new()),
            progress_ready: Mutex::new(HashSet::new()),
        });
        backend
            .function(COLLECT, collect)?
            .suppress_success_diagnostics(COLLECT)?;
        backend.function(INVOKE, invoke)?.function(RERUN, rerun)?;
        backend.on_initialize({
            let runs = Arc::clone(&runs);
            move |init| {
                if init.functions_version().is_some() {
                    runs.start_registration()?;
                }
                Ok(())
            }
        });
        backend.on_shutdown({
            let runs = Arc::clone(&runs);
            move || runs.close()
        });
        for method in [
            "lithe/host/languageServer/didChangeState",
            "lithe/host/languageServer/didReceiveNotification",
        ] {
            let runs = Arc::clone(&runs);
            backend.on_host_notification(method, move |params| {
                // Use standard progress and diagnostics: serverStatus requires
                // a rust-analyzer capability the host does not advertise.
                // Each boundary refreshes only once per context generation.
                let progress =
                    params["method"] == "$/progress" && params["params"]["value"]["kind"] == "end";
                let ready = params["state"] == "running"
                    || params["method"] == "textDocument/publishDiagnostics"
                    || progress;
                if params["serverID"] != "rust" || !ready {
                    return Ok(());
                }
                let reference = WorkspaceContext::from_value(&params["context"])?;
                let key = (reference.context_id().to_owned(), reference.generation());
                let mut analysis_ready = runs.analysis_ready.lock().unwrap();
                let mut progress_ready = runs.progress_ready.lock().unwrap();
                if params["state"] == "running" {
                    analysis_ready.remove(&key);
                    progress_ready.remove(&key);
                } else if progress {
                    if !progress_ready.insert(key) {
                        return Ok(());
                    }
                } else if !analysis_ready.insert(key) {
                    // One refresh after initial analysis is sufficient. Edits
                    // already make the host collect from the current buffer.
                    return Ok(());
                }
                drop(progress_ready);
                drop(analysis_ready);
                let mut bindings = runs.bindings.lock().unwrap();
                if bindings
                    .get(reference.context_id())
                    .is_some_and(|(generation, _)| *generation == reference.generation())
                {
                    if let Some((_, old)) = bindings.remove(reference.context_id()) {
                        old.dispose()?;
                    }
                }
                drop(bindings);
                runs.sync_reporting();
                Ok(())
            })?;
        }
        Ok(runs)
    }

    /// The SDK holds its initialization state through the response. The one
    /// startup worker waits for that boundary, with a deadline and cancellation.
    fn start_registration(self: &Arc<Self>) -> Result<(), FunctionError> {
        let runs = Arc::clone(self);
        let worker = thread::Builder::new()
            .name("rust-run-actions".into())
            .spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !runs.handle.host().negotiated() {
                    if runs.stop.wait_timeout(Duration::from_millis(10)) {
                        return;
                    }
                    if Instant::now() >= deadline {
                        let _ = runs.handle.diagnostics().degraded(
                            "notification",
                            "rust.run.registrationFailed",
                            Some(1),
                        );
                        return;
                    }
                }
                runs.sync_reporting();
            })
            .map_err(|_| FunctionError::internal("rust.run.registrationUnavailable"))?;
        *self.worker.lock().unwrap() = Some(worker);
        Ok(())
    }

    pub fn sync_reporting(&self) {
        if self.stop.is_cancelled() {
            return;
        }
        if let Err(error) = self.sync() {
            if !self.stop.is_cancelled() && error.code() != "plugin.host.contextExpired" {
                let _ = self.handle.diagnostics().degraded(
                    "notification",
                    "rust.run.registrationFailed",
                    Some(1),
                );
            }
        }
    }

    fn sync(&self) -> Result<(), lithe_plugin_sdk::SdkError> {
        let host = self.handle.host().with_cancellation(&self.stop);
        if !host.supports("lithe/host/editor/registerActions")?
            || !host.supports("lithe/host/run/start")?
        {
            return Ok(());
        }
        let contexts = host.workspace().list_contexts()?;
        let mut bindings = self.bindings.lock().unwrap();
        let mut seen = HashSet::new();
        for context in contexts["contexts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|context| context["authority"]["kind"] == "local")
            .take(32)
        {
            let reference = WorkspaceContext::from_value(context)?;
            let id = reference.context_id().to_owned();
            seen.insert(id.clone());
            if bindings
                .get(&id)
                .is_some_and(|(generation, _)| *generation == reference.generation())
            {
                continue;
            }
            if let Some((_, old)) = bindings.remove(&id) {
                old.dispose()?;
            }
            let subscription = host.editor().register_actions(
                &reference,
                json!({
                    "id": "rustRunActions", "function": COLLECT,
                    "selector": {"fileExtensions": ["rs"], "fileNames": []}
                }),
            )?;
            bindings.insert(id, (reference.generation(), subscription));
        }
        let gone: Vec<_> = bindings
            .keys()
            .filter(|id| !seen.contains(*id))
            .cloned()
            .collect();
        for id in gone {
            if let Some((_, old)) = bindings.remove(&id) {
                old.dispose()?;
            }
        }
        self.analysis_ready
            .lock()
            .unwrap()
            .retain(|(id, generation)| {
                bindings
                    .get(id)
                    .is_some_and(|(current, _)| current == generation)
            });
        self.progress_ready
            .lock()
            .unwrap()
            .retain(|(id, generation)| {
                bindings
                    .get(id)
                    .is_some_and(|(current, _)| current == generation)
            });
        Ok(())
    }

    fn close(&self) {
        self.stop.cancel();
        if let Some(worker) = self.worker.lock().unwrap().take() {
            // Cancelling also ends any outstanding SDK host request.
            if worker.join().is_err() {
                let _ = self.handle.diagnostics().degraded(
                    "shutdown",
                    "rust.run.registrationFailed",
                    Some(1),
                );
            }
        }
        // The host withdraws all session bindings atomically at shutdown.
        self.bindings.lock().unwrap().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_the_exact_test_selector_and_toolchain() {
        let directory = crate::paths::scratch("run-process");
        let root = directory.join("project with spaces 中文");
        std::fs::create_dir_all(root.join("member")).unwrap();
        let runnable = json!({"args": {"cwd": root.join("member"), "cargoArgs": ["test", "-p", "member", "--lib"],
            "cargoExtraArgs": ["--features", "extra"], "executableArgs": ["tests::one", "--exact", "--nocapture"],
            "environment": {"RUST_BACKTRACE": "1"}}});
        let process = process(&root, &runnable).unwrap();
        assert_eq!(
            process["arguments"],
            json!([
                "test",
                "-p",
                "member",
                "--lib",
                "--features",
                "extra",
                "--",
                "tests::one",
                "--exact",
                "--nocapture"
            ])
        );
        assert_eq!(process["workingDirectory"], "member");
        let mut outside = runnable;
        outside["args"]["cwd"] = json!(directory);
        assert!(super::process(&root, &outside).is_err());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn file_uris_compare_decoded_native_paths() {
        let root = crate::paths::scratch("run-uri");
        let path = root.join("main 中文 #.rs");
        std::fs::write(&path, "fn main() {}\n").unwrap();
        let uri = url::Url::from_file_path(&path).unwrap();
        assert!(same_file(uri.as_str(), &path));
        assert!(same_file(&uri.as_str().replace("%E4", "%e4"), &path));
        assert!(!same_file(&format!("{uri}#fragment"), &path));
        assert!(!same_file("https://example.invalid/main.rs", &path));
        assert!(!same_file(uri.as_str(), &root.join("another.rs")));
        #[cfg(windows)]
        {
            let drive = path.to_str().unwrap()[..1].to_ascii_lowercase();
            let lower = format!("file:///{drive}{}", &uri.as_str()[9..]);
            assert!(same_file(&lower, &path), "{lower}");
            let verbatim = std::fs::canonicalize(&path).unwrap();
            assert!(same_file(uri.as_str(), &verbatim));
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ranges_follow_utf16_and_crlf_without_splitting_surrogates() {
        let source = "// 😀\r\nfn main() {}\r\n";
        let range = |line, start, end| json!({"start": {"line": line, "character": start}, "end": {"line": line, "character": end}});
        assert!(valid_range(source, &range(0, 3, 5)));
        assert!(!valid_range(source, &range(0, 4, 5)));
        assert!(!valid_range(source, &range(0, 5, 6)));
        assert!(!valid_range(source, &range(3, 0, 0)));
        assert!(!valid_range(source, &range(1, 4, 2)));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_cannot_redirect_cargo_outside_the_workspace() {
        let root = crate::paths::scratch("run-link");
        let outside = crate::paths::scratch("run-link-outside");
        std::os::unix::fs::symlink(&outside, root.join("member")).unwrap();
        let runnable = json!({"args": {"cwd": root.join("member"), "cargoArgs": ["run"], "executableArgs": []}});
        assert!(process(&root, &runnable).is_err());
        std::fs::remove_dir_all(root).unwrap();
        std::fs::remove_dir_all(outside).unwrap();
    }
}
