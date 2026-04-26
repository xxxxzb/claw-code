//! Node.js plugin bridge for running JS/TS plugins in a subprocess.
//!
//! Spawns a Node.js child process and communicates via JSON-RPC 2.0 over stdio,
//! allowing existing JS plugins to run without modification.
//!
//! Response routing: each `call_method` sends a JSON-RPC request with a unique
//! ID and waits on an mpsc channel. A background reader thread parses incoming
//! JSON-RPC responses and routes them by ID to the matching waiter.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::Value;

type ResponseMap = Arc<Mutex<HashMap<u64, mpsc::Sender<JsonRpcResponse>>>>;

/// A Node.js subprocess bridge for plugin execution.
pub struct NodeBridge {
    child: Mutex<Child>,
    stdin: Mutex<Box<dyn Write + Send>>,
    next_id: Mutex<u64>,
    response_map: ResponseMap,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JsonRpcRequest {
    jsonrpc: String,
    method: String,
    params: Value,
    id: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JsonRpcResponse {
    jsonrpc: String,
    #[serde(default)]
    result: Value,
    #[serde(default)]
    error: Option<Value>,
    id: u64,
}

#[derive(Debug, Clone)]
pub struct PluginCallResult {
    pub success: bool,
    pub data: Value,
    pub error: Option<String>,
}

impl NodeBridge {
    /// Spawn a Node.js subprocess for the given plugin script.
    pub fn spawn(plugin_path: &Path) -> std::io::Result<Self> {
        let mut child = Command::new("node")
            .arg(plugin_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        let stdin = child.stdin.take()
            .ok_or_else(|| std::io::Error::new(
                std::io::ErrorKind::Other,
                "failed to open stdin for plugin bridge",
            ))?;
        let stdout = child.stdout.take()
            .ok_or_else(|| std::io::Error::new(
                std::io::ErrorKind::Other,
                "failed to open stdout for plugin bridge",
            ))?;

        let response_map: ResponseMap = Arc::new(Mutex::new(HashMap::new()));
        let reader_map = response_map.clone();

        // Background reader thread that routes responses by request ID
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                let line = line.trim().to_string();
                if line.is_empty() { continue; }

                match serde_json::from_str::<JsonRpcResponse>(&line) {
                    Ok(response) => {
                        let id = response.id;
                        let mut map = reader_map.lock().unwrap();
                        if let Some(sender) = map.remove(&id) {
                            let _ = sender.send(response);
                        }
                    }
                    Err(_) => {
                        eprintln!("[plugin-bridge] unparseable response: {line}");
                    }
                }
            }
        });

        Ok(Self {
            child: Mutex::new(child),
            stdin: Mutex::new(Box::new(stdin)),
            next_id: Mutex::new(1),
            response_map,
        })
    }

    /// Call a method on the plugin and wait for the JSON-RPC response.
    pub fn call_method(&self, method: &str, params: Value) -> std::io::Result<PluginCallResult> {
        let id = {
            let mut next = self.next_id.lock().unwrap();
            let id = *next;
            *next += 1;
            id
        };

        let (tx, rx) = mpsc::channel();
        {
            let mut map = self.response_map.lock().unwrap();
            map.insert(id, tx);
        }

        let request = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            method: method.to_string(),
            params,
            id,
        };

        let request_json = serde_json::to_string(&request)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))?;

        {
            let mut stdin = self.stdin.lock().unwrap();
            writeln!(stdin, "{request_json}")?;
            stdin.flush()?;
        }

        // Wait for response with 30s timeout
        match rx.recv_timeout(std::time::Duration::from_secs(30)) {
            Ok(response) => {
                // Clean up in case of late duplicates
                {
                    let mut map = self.response_map.lock().unwrap();
                    map.remove(&id);
                }

                if let Some(error) = response.error {
                    Ok(PluginCallResult {
                        success: false,
                        data: response.result,
                        error: Some(error.to_string()),
                    })
                } else {
                    Ok(PluginCallResult {
                        success: true,
                        data: response.result,
                        error: None,
                    })
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let mut map = self.response_map.lock().unwrap();
                map.remove(&id);
                Ok(PluginCallResult {
                    success: false,
                    data: Value::Null,
                    error: Some(format!("plugin call '{method}' timed out after 30s")),
                })
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Ok(PluginCallResult {
                    success: false,
                    data: Value::Null,
                    error: Some("plugin bridge disconnected".to_string()),
                })
            }
        }
    }

    /// Call a method with a custom timeout.
    pub fn call_method_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout_secs: u64,
    ) -> std::io::Result<PluginCallResult> {
        let id = {
            let mut next = self.next_id.lock().unwrap();
            let id = *next;
            *next += 1;
            id
        };

        let (tx, rx) = mpsc::channel();
        {
            let mut map = self.response_map.lock().unwrap();
            map.insert(id, tx);
        }

        let request = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            method: method.to_string(),
            params,
            id,
        };

        let request_json = serde_json::to_string(&request)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))?;

        {
            let mut stdin = self.stdin.lock().unwrap();
            writeln!(stdin, "{request_json}")?;
            stdin.flush()?;
        }

        match rx.recv_timeout(std::time::Duration::from_secs(timeout_secs)) {
            Ok(response) => {
                if let Some(error) = response.error {
                    Ok(PluginCallResult {
                        success: false,
                        data: response.result,
                        error: Some(error.to_string()),
                    })
                } else {
                    Ok(PluginCallResult {
                        success: true,
                        data: response.result,
                        error: None,
                    })
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(PluginCallResult {
                success: false,
                data: Value::Null,
                error: Some(format!("plugin call '{method}' timed out after {timeout_secs}s")),
            }),
            Err(mpsc::RecvTimeoutError::Disconnected) => Ok(PluginCallResult {
                success: false,
                data: Value::Null,
                error: Some("plugin bridge disconnected".to_string()),
            }),
        }
    }

    /// Check if the subprocess is still alive.
    pub fn is_alive(&self) -> bool {
        self.child.try_lock()
            .ok()
            .and_then(|mut c| c.try_wait().ok())
            .flatten()
            .is_none()
    }
}

impl Drop for NodeBridge {
    fn drop(&mut self) {
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Discover Node.js plugins in a directory.
pub fn discover_node_plugins(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut plugins = Vec::new();
    if !root.exists() {
        return Ok(plugins);
    }

    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            let index_js = path.join("index.js");
            let plugin_json = path.join("plugin.json");
            if index_js.exists() || plugin_json.exists() {
                plugins.push(path);
            }
        } else if path.extension().map_or(false, |ext| ext == "js" || ext == "mjs") {
            plugins.push(path);
        }
    }

    Ok(plugins)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_plugin_directories_with_index_js() {
        let dir = std::env::temp_dir().join("bridge-test-plugins");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("my-plugin")).unwrap();
        std::fs::write(dir.join("my-plugin").join("index.js"), "// plugin").unwrap();

        let plugins = discover_node_plugins(&dir).unwrap();
        assert_eq!(plugins.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_directory_finds_no_plugins() {
        let dir = std::env::temp_dir().join("bridge-test-empty");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let plugins = discover_node_plugins(&dir).unwrap();
        assert!(plugins.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn response_routing_matches_request_ids() {
        let map: ResponseMap = Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx) = mpsc::channel();

        map.lock().unwrap().insert(42, tx);

        // Simulate a response arriving for id 42
        let response = JsonRpcResponse {
            jsonrpc: "2.0".into(),
            result: Value::String("hello".into()),
            error: None,
            id: 42,
        };

        {
            let mut map = map.lock().unwrap();
            if let Some(sender) = map.remove(&42) {
                sender.send(response).unwrap();
            }
        }

        let result = rx.recv_timeout(std::time::Duration::from_secs(1)).unwrap();
        assert_eq!(result.id, 42);
        assert_eq!(result.result, Value::String("hello".into()));
    }
}
