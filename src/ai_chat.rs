use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;
use std::time::Duration;

use eframe::egui::{self, Color32, FontId, RichText, Stroke};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatRole {
    User,
    Assistant,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatBackendMode {
    CortexServer,
    OpenAiCompatible,
}

#[derive(Debug, Clone)]
pub struct TokenUsageInfo {
    pub prompt_tokens: Option<u64>,
    pub candidates_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
}

impl TokenUsageInfo {
    fn from_json(v: &Value) -> Option<Self> {
        let u = v.get("usage")?;
        if u.is_null() {
            return None;
        }
        let prompt = u.get("prompt_tokens").and_then(|x| x.as_u64());
        let cand = u.get("candidates_tokens").and_then(|x| x.as_u64());
        let total = u.get("total_tokens").and_then(|x| x.as_u64());
        if prompt.is_none() && cand.is_none() && total.is_none() {
            return None;
        }
        Some(Self {
            prompt_tokens: prompt,
            candidates_tokens: cand,
            total_tokens: total,
        })
    }

    fn format_short(&self) -> String {
        format!(
            "tokeni: prompt={}, răspuns={}, total={}",
            self.prompt_tokens.unwrap_or(0),
            self.candidates_tokens.unwrap_or(0),
            self.total_tokens.unwrap_or(0),
        )
    }
}

#[derive(Clone, Debug, Default)]
struct LocalCortexManifest {
    project_id: Option<i64>,
    name: Option<String>,
    project_type: Option<String>,
    git_remote: Option<String>,
}

fn normalize_git_remote(raw: &str) -> String {
    let s = raw.trim().trim_end_matches(".git");
    if let Some(rest) = s.strip_prefix("git@") {
        return rest.replacen(':', "/", 1).to_ascii_lowercase();
    }
    s.strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .unwrap_or(s)
        .to_ascii_lowercase()
}

fn detect_git_remote(root: &Path) -> Option<String> {
    let git_cfg = root.join(".git/config");
    let content = std::fs::read_to_string(git_cfg).ok()?;
    let mut in_origin = false;
    for line in content.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_origin = t.eq_ignore_ascii_case("[remote \"origin\"]");
            continue;
        }
        if in_origin {
            if let Some(rest) = t.strip_prefix("url") {
                let val = rest.trim_start_matches('=').trim();
                if !val.is_empty() {
                    return Some(normalize_git_remote(val));
                }
            }
        }
    }
    None
}

fn read_cortex_manifest(root: &Path) -> LocalCortexManifest {
    let Ok(text) = std::fs::read_to_string(root.join(".cortex.toml")) else {
        return LocalCortexManifest::default();
    };
    let mut m = LocalCortexManifest::default();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
        match key {
            "project_id" => m.project_id = val.parse::<i64>().ok(),
            "name" => {
                if !val.is_empty() {
                    m.name = Some(val);
                }
            }
            "project_type" => {
                if !val.is_empty() {
                    m.project_type = Some(val);
                }
            }
            "git_remote" => {
                if !val.is_empty() {
                    m.git_remote = Some(normalize_git_remote(&val));
                }
            }
            _ => {}
        }
    }
    m
}

fn upsert_dotenv_keys(env_path: &Path, updates: &[(&str, &str)]) -> Result<(), String> {
    let existing = std::fs::read_to_string(env_path).unwrap_or_default();
    let mut lines: Vec<String> = existing.lines().map(ToString::to_string).collect();
    let mut handled = vec![false; updates.len()];

    for line in &mut lines {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let without_export = trimmed.strip_prefix("export ").unwrap_or(trimmed);
        let Some((raw_key, _)) = without_export.split_once('=') else {
            continue;
        };
        let key = raw_key.trim().to_string();

        let mut replacement = None;
        for (idx, (target_key, target_val)) in updates.iter().enumerate() {
            if key == *target_key {
                replacement = Some(format!("{target_key}={target_val}"));
                handled[idx] = true;
                break;
            }
        }

        if let Some(new_line) = replacement {
            *line = new_line;
        }
    }

    for (idx, (target_key, target_val)) in updates.iter().enumerate() {
        if !handled[idx] && !target_val.is_empty() {
            lines.push(format!("{target_key}={target_val}"));
        }
    }

    let mut out = lines.join("\n");
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }

    std::fs::write(env_path, out)
        .map_err(|e| format!("Nu pot scrie {}: {e}", env_path.display()))
}

fn write_cortex_manifest(
    root: &Path,
    project_id: i64,
    name: &str,
    project_type: &str,
    git_remote: Option<&str>,
) {
    let mut out = String::from("[cortex]\n");
    out.push_str(&format!("project_id = {project_id}\n"));
    out.push_str(&format!("name = \"{}\"\n", name.replace('"', "")));
    out.push_str(&format!("project_type = \"{}\"\n", project_type.replace('"', "")));
    if let Some(gr) = git_remote.filter(|s| !s.is_empty()) {
        out.push_str(&format!("git_remote = \"{}\"\n", gr.replace('"', "")));
    }
    let _ = std::fs::write(root.join(".cortex.toml"), out);
}

#[derive(Debug, Clone)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
    pub attached_file: Option<String>,
    pub mentioned_files: Vec<String>,
    pub usage: Option<TokenUsageInfo>,
}

#[derive(Clone)]
pub struct ActiveFileContext {
    pub file_name: String,
    pub relative_path: String,
    pub extension: Option<String>,
    pub content: String,
}

pub enum AiAction {
    None,
    InsertCode(String),
    ReplaceFile(String),
}

#[derive(Clone)]
struct CortexProjectItem {
    id: i64,
    name: String,
    project_type: String,
}

#[derive(Clone)]
struct AiConfig {
    mode: ChatBackendMode,
    cortex_url: String,
    cortex_token: String,
    cortex_provider: String,
    cortex_ollama_model: Option<String>,
    api_url: String,
    model: String,
    api_key: String,
}

impl Default for AiConfig {
    fn default() -> Self {
        let cortex_url =
            std::env::var("CORTEX_URL").unwrap_or_else(|_| "http://localhost:7878".to_string());
        let cortex_token = std::env::var("CORTEX_API_KEY").unwrap_or_default();
        let cortex_provider =
            std::env::var("CORTEX_PROVIDER").unwrap_or_else(|_| "google".to_string());
        let cortex_ollama_model = std::env::var("CORTEX_OLLAMA_MODEL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let env_key = std::env::var("OPENAI_API_KEY").unwrap_or_default();
        let (api_url, model, api_key) = if env_key.is_empty() {
            (
                "http://localhost:11434/v1/chat/completions".to_string(),
                "qwen2.5-coder:7b".to_string(),
                String::new(),
            )
        } else {
            (
                "https://api.openai.com/v1/chat/completions".to_string(),
                "gpt-4o-mini".to_string(),
                env_key,
            )
        };

        Self {
            mode: ChatBackendMode::CortexServer,
            cortex_url,
            cortex_token,
            cortex_provider,
            cortex_ollama_model,
            api_url,
            model,
            api_key,
        }
    }
}

enum ChatWorkerEvent {
    ProjectsLoaded(Result<Vec<CortexProjectItem>, String>),
    ProjectResolved(Result<(Option<CortexProjectItem>, Option<String>), String>),
    OllamaModelsLoaded(Result<Vec<String>, String>),
    HistoryLoaded(Result<Vec<ChatMessage>, String>),
    ChatReply(Result<ChatMessage, String>),
    IndexFinished(Result<String, String>),
}

enum MessageBlock {
    Text(String),
    Code { lang: String, code: String },
}

fn parse_message_blocks(content: &str) -> Vec<MessageBlock> {
    let mut blocks = Vec::new();
    let mut text_buf = String::new();
    let mut code_buf = String::new();
    let mut in_code = false;
    let mut code_lang = String::new();

    for line in content.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if in_code {
                blocks.push(MessageBlock::Code {
                    lang: std::mem::take(&mut code_lang),
                    code: code_buf.trim_end_matches('\n').to_string(),
                });
                code_buf.clear();
                in_code = false;
            } else {
                if !text_buf.trim().is_empty() {
                    blocks.push(MessageBlock::Text(text_buf.trim().to_string()));
                }
                text_buf.clear();
                code_lang = rest.trim().to_string();
                in_code = true;
            }
        } else if in_code {
            if !code_buf.is_empty() {
                code_buf.push('\n');
            }
            code_buf.push_str(line);
        } else {
            if !text_buf.is_empty() {
                text_buf.push('\n');
            }
            text_buf.push_str(line);
        }
    }

    if in_code {
        blocks.push(MessageBlock::Code {
            lang: code_lang,
            code: code_buf,
        });
    } else if !text_buf.trim().is_empty() {
        blocks.push(MessageBlock::Text(text_buf.trim().to_string()));
    }

    if blocks.is_empty() && !content.is_empty() {
        blocks.push(MessageBlock::Text(content.to_string()));
    }

    blocks
}

fn compute_sha256_hex(content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(&mut hex, "{:02x}", b);
    }
    hex
}

fn to_relative_path(project_root: Option<&Path>, file_path: &Path) -> String {
    if let Some(root) = project_root {
        if let Ok(rel) = file_path.strip_prefix(root) {
            let s = rel.to_string_lossy().replace('\\', "/");
            if !s.is_empty() {
                return s;
            }
        }
    }
    file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Untitled")
        .to_string()
}

fn collect_mentioned_files(prompt: &str, project_root: Option<&Path>) -> Vec<(String, String)> {
    let mut targets: Vec<String> = Vec::new();
    let mut seen = HashSet::new();

    for raw in prompt.split_whitespace() {
        let cleaned = raw.trim_matches(|c: char| {
            matches!(
                c,
                ',' | ';' | ':' | '!' | '?' | '(' | ')' | '[' | ']' | '"' | '\''
            )
        });
        if let Some(rest) = cleaned.strip_prefix('@') {
            let target = rest.trim();
            if !target.is_empty() {
                let key = target.to_ascii_lowercase();
                if seen.insert(key) {
                    targets.push(target.to_string());
                }
            }
        }
    }

    if targets.is_empty() {
        return Vec::new();
    }

    let mut found = Vec::new();
    let mut found_keys = HashSet::new();

    for target in targets {
        let target_norm = target.replace('\\', "/");
        let target_lower = target_norm.to_ascii_lowercase();

        if let Some(root) = project_root {
            let direct = root.join(&target_norm);
            if direct.is_file() {
                if let Ok(content) = std::fs::read_to_string(&direct) {
                    if content.len() <= 65_000 && found_keys.insert(target_lower.clone()) {
                        found.push((target_norm.clone(), content));
                        continue;
                    }
                }
            }

            let mut stack = vec![root.to_path_buf()];
            while let Some(dir) = stack.pop() {
                let Ok(entries) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let path = entry.path();
                    let name = entry.file_name().to_string_lossy().to_string();
                    if path.is_dir() {
                        if matches!(
                            name.as_str(),
                            ".git" | "target" | "node_modules" | ".idea" | ".vscode"
                        ) {
                            continue;
                        }
                        stack.push(path);
                    } else if path.is_file() {
                        let rel = path
                            .strip_prefix(root)
                            .unwrap_or(&path)
                            .to_string_lossy()
                            .replace('\\', "/");
                        let rel_lower = rel.to_ascii_lowercase();
                        let fname_lower = name.to_ascii_lowercase();

                        if fname_lower == target_lower
                            || rel_lower == target_lower
                            || rel_lower.ends_with(&format!("/{}", target_lower))
                        {
                            if let Ok(content) = std::fs::read_to_string(&path) {
                                if content.len() <= 65_000 && found_keys.insert(rel_lower.clone()) {
                                    found.push((rel, content));
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    found
}

fn build_http_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout_read(Duration::from_secs(120))
        .build()
}

fn apply_cortex_auth(req: ureq::Request, token: &str) -> ureq::Request {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        req
    } else {
        req.set("Authorization", &format!("Bearer {}", trimmed))
    }
}

fn parse_ollama_models_json(body: &Value) -> Vec<String> {
    let raw_list = body
        .get("models")
        .and_then(|v| v.as_array())
        .cloned()
        .or_else(|| body.as_array().cloned())
        .unwrap_or_default();

    let mut out = Vec::new();
    let mut seen = HashSet::new();

    for item in raw_list {
        let name = item
            .as_str()
            .or_else(|| item.get("name").and_then(|v| v.as_str()))
            .or_else(|| item.get("model").and_then(|v| v.as_str()))
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if let Some(n) = name {
            if seen.insert(n.to_ascii_lowercase()) {
                out.push(n.to_string());
            }
        }
    }

    out
}

pub struct AiChatPanel {
    messages: Vec<ChatMessage>,
    input: String,
    include_active_file: bool,
    show_settings: bool,
    config: AiConfig,
    projects: Vec<CortexProjectItem>,
    selected_project_id: Option<i64>,
    ollama_models: Vec<String>,
    ollama_models_loaded: bool,
    last_matched_root: Option<PathBuf>,
    project_sync_started: bool,
    pub status_note: String,
    tx: Option<Sender<ChatWorkerEvent>>,
    rx: Option<Receiver<ChatWorkerEvent>>,
    is_loading: bool,
    input_focused: bool,
    focus_input_next_frame: bool,
}

impl Default for AiChatPanel {
    fn default() -> Self {
        let config = AiConfig::default();
        let mut panel = Self {
            messages: vec![ChatMessage {
                role: ChatRole::Assistant,
                content: "Salut! Sunt conectat la **Cortex Server** (RAG `pgvector` + istoric persistent). Poți folosi `@nume_fisier` pentru a atașa fișiere din proiect și comuta între **Google** și **Ollama** (inclusiv modelul Ollama).\n\nApasă **⚙** pentru URL-ul serverului (`http://localhost:7878` sau URL-ul tău HTTPS) și Bearer token.".to_string(),
                attached_file: None,
                mentioned_files: Vec::new(),
                usage: None,
            }],
            input: String::new(),
            include_active_file: true,
            show_settings: false,
            config,
            projects: Vec::new(),
            selected_project_id: None,
            ollama_models: Vec::new(),
            ollama_models_loaded: false,
            last_matched_root: None,
            project_sync_started: false,
            status_note: "Cortex: neconectat încă".to_string(),
            tx: None,
            rx: None,
            is_loading: false,
            input_focused: false,
            focus_input_next_frame: false,
        };
        panel.init_channel();
        panel
    }
}

impl AiChatPanel {
    fn init_channel(&mut self) {
        if self.tx.is_none() || self.rx.is_none() {
            let (tx, rx) = mpsc::channel();
            self.tx = Some(tx);
            self.rx = Some(rx);
        }
    }

    fn sender(&mut self) -> Sender<ChatWorkerEvent> {
        self.init_channel();
        self.tx.clone().expect("channel initialized")
    }

    pub fn request_focus(&mut self) {
        self.focus_input_next_frame = true;
    }

    pub fn clear_history(&mut self) {
        self.messages.clear();
        if self.config.mode == ChatBackendMode::CortexServer {
            if let Some(pid) = self.selected_project_id {
                let base_url = self.config.cortex_url.trim_end_matches('/').to_string();
                let token = self.config.cortex_token.clone();
                thread::spawn(move || {
                    let agent = build_http_agent();
                    let url = format!("{base_url}/api/history?project_id={pid}");
                    let _ = apply_cortex_auth(agent.delete(&url), &token).call();
                });
            }
        }
    }

    pub fn fetch_ollama_models(&mut self, ctx: &egui::Context) {
        if self.config.mode != ChatBackendMode::CortexServer {
            return;
        }
        let base_url = self.config.cortex_url.trim_end_matches('/').to_string();
        let token = self.config.cortex_token.clone();
        let tx = self.sender();
        let repaint_ctx = ctx.clone();

        thread::spawn(move || {
            let agent = build_http_agent();
            let url = format!("{base_url}/api/ollama/models");
            let res = match apply_cortex_auth(agent.get(&url), &token).call() {
                Ok(resp) => match resp.into_json::<Value>() {
                    Ok(body) => Ok(parse_ollama_models_json(&body)),
                    Err(e) => Err(format!("Eroare JSON /api/ollama/models: {e}")),
                },
                Err(e) => Err(format!("Eroare /api/ollama/models: {e}")),
            };
            let _ = tx.send(ChatWorkerEvent::OllamaModelsLoaded(res));
            repaint_ctx.request_repaint();
        });
    }

    pub fn fetch_projects_list(&mut self, ctx: &egui::Context) {
        if self.config.mode != ChatBackendMode::CortexServer {
            return;
        }
        let base_url = self.config.cortex_url.trim_end_matches('/').to_string();
        let token = self.config.cortex_token.clone();
        let tx = self.sender();
        let repaint_ctx = ctx.clone();

        thread::spawn(move || {
            let agent = build_http_agent();
            let url = format!("{base_url}/api/projects");
            let res = match apply_cortex_auth(agent.get(&url), &token).call() {
                Ok(resp) => match resp.into_json::<Value>() {
                    Ok(arr) => {
                        let mut items = Vec::new();
                        if let Some(list) = arr.as_array() {
                            for p in list {
                                if let (Some(id), Some(name)) = (
                                    p.get("id").and_then(|v| v.as_i64()),
                                    p.get("name").and_then(|v| v.as_str()),
                                ) {
                                    let ptype = p
                                        .get("project_type")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("cpp_code")
                                        .to_string();
                                    items.push(CortexProjectItem {
                                        id,
                                        name: name.to_string(),
                                        project_type: ptype,
                                    });
                                }
                            }
                        }
                        Ok(items)
                    }
                    Err(e) => Err(format!("Eroare JSON /api/projects: {e}")),
                },
                Err(e) => Err(format!("Cortex /api/projects indisponibil: {e}")),
            };
            let _ = tx.send(ChatWorkerEvent::ProjectsLoaded(res));
            repaint_ctx.request_repaint();
        });
    }

    pub fn resolve_current_project(
        &mut self,
        project_root: Option<&Path>,
        create_if_missing: bool,
        ctx: &egui::Context,
    ) {
        if self.config.mode != ChatBackendMode::CortexServer {
            return;
        }

        let manifest = project_root.map(read_cortex_manifest).unwrap_or_default();
        let folder_name = project_root
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .map(|s| s.to_string());
        let root_path_str = project_root.map(|p| p.to_string_lossy().to_string());
        let git_remote = manifest
            .git_remote
            .or_else(|| project_root.and_then(detect_git_remote));

        let payload = json!({
            "project_id": manifest.project_id.or(self.selected_project_id),
            "name": manifest.name.or(folder_name),
            "root_path": root_path_str,
            "git_remote": git_remote,
            "project_type": manifest.project_type,
            "create_if_missing": create_if_missing,
        });

        let base_url = self.config.cortex_url.trim_end_matches('/').to_string();
        let token = self.config.cortex_token.clone();
        let tx = self.sender();
        let repaint_ctx = ctx.clone();

        thread::spawn(move || {
            let agent = build_http_agent();
            let url = format!("{base_url}/api/projects/resolve");
            let res = match apply_cortex_auth(
                agent.post(&url).set("Content-Type", "application/json"),
                &token,
            )
            .send_json(payload)
            {
                Ok(resp) => match resp.into_json::<Value>() {
                    Ok(body) => {
                        let matched_by = body
                            .get("matched_by")
                            .and_then(|v| v.as_str())
                            .map(str::to_string);
                        let proj = body.get("project").and_then(|p| {
                            if p.is_null() {
                                return None;
                            }
                            let id = p.get("id")?.as_i64()?;
                            let name = p.get("name")?.as_str()?.to_string();
                            let project_type = p
                                .get("project_type")
                                .and_then(|v| v.as_str())
                                .unwrap_or("cpp_code")
                                .to_string();
                            Some(CortexProjectItem {
                                id,
                                name,
                                project_type,
                            })
                        });
                        Ok((proj, matched_by))
                    }
                    Err(e) => Err(format!("Eroare JSON /api/projects/resolve: {e}")),
                },
                Err(e) => Err(format!("Eroare /api/projects/resolve: {e}")),
            };

            let _ = tx.send(ChatWorkerEvent::ProjectResolved(res));
            repaint_ctx.request_repaint();
        });
    }

    pub fn sync_project_with_root(&mut self, project_root: Option<&Path>, ctx: &egui::Context) {
        if self.config.mode != ChatBackendMode::CortexServer {
            return;
        }

        let matched_changed = project_root.map(|p| p.to_path_buf()) != self.last_matched_root;
        if !matched_changed && self.project_sync_started {
            return;
        }
        self.project_sync_started = true;
        self.last_matched_root = project_root.map(|p| p.to_path_buf());

        if !self.ollama_models_loaded {
            self.fetch_ollama_models(ctx);
        }
        self.fetch_projects_list(ctx);
        self.resolve_current_project(project_root, false, ctx);
    }

    pub fn load_history_for_project(&mut self, project_id: i64, ctx: &egui::Context) {
        if self.config.mode != ChatBackendMode::CortexServer {
            return;
        }
        let base_url = self.config.cortex_url.trim_end_matches('/').to_string();
        let token = self.config.cortex_token.clone();
        let tx = self.sender();
        let repaint_ctx = ctx.clone();

        thread::spawn(move || {
            let agent = build_http_agent();
            let url = format!("{base_url}/api/history?project_id={project_id}&limit=20");
            let res = match apply_cortex_auth(agent.get(&url), &token).call() {
                Ok(resp) => match resp.into_json::<Value>() {
                    Ok(val) => {
                        let mut msgs = Vec::new();
                        if let Some(arr) = val.as_array() {
                            for item in arr {
                                let role_str = item
                                    .get("role")
                                    .and_then(|r| r.as_str())
                                    .unwrap_or("assistant");
                                let content = item
                                    .get("content")
                                    .and_then(|c| c.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                if content.is_empty() {
                                    continue;
                                }
                                let role = if role_str == "user" {
                                    ChatRole::User
                                } else {
                                    ChatRole::Assistant
                                };
                                msgs.push(ChatMessage {
                                    role,
                                    content,
                                    attached_file: None,
                                    mentioned_files: Vec::new(),
                                    usage: None,
                                });
                            }
                        }
                        Ok(msgs)
                    }
                    Err(e) => Err(format!("Eroare JSON /api/history: {e}")),
                },
                Err(e) => Err(format!("Eroare la încărcarea istoricului: {e}")),
            };

            let _ = tx.send(ChatWorkerEvent::HistoryLoaded(res));
            repaint_ctx.request_repaint();
        });
    }

    pub fn notify_file_saved(
        &mut self,
        project_root: Option<&Path>,
        file_path: &Path,
        content: &str,
        ctx: &egui::Context,
    ) {
        if self.config.mode != ChatBackendMode::CortexServer {
            return;
        }
        let Some(project_id) = self.selected_project_id else {
            return;
        };

        let rel_path = to_relative_path(project_root, file_path);
        let sha256 = compute_sha256_hex(content);
        let base_url = self.config.cortex_url.trim_end_matches('/').to_string();
        let token = self.config.cortex_token.clone();
        let content_owned = content.to_string();
        let tx = self.sender();
        let repaint_ctx = ctx.clone();

        thread::spawn(move || {
            let agent = build_http_agent();
            let url = format!("{base_url}/api/index");
            let payload = json!({
                "project_id": project_id,
                "files": [{
                    "relative_path": rel_path,
                    "content": content_owned,
                    "sha256": sha256
                }]
            });

            let res = match apply_cortex_auth(
                agent.post(&url).set("Content-Type", "application/json"),
                &token,
            )
            .send_json(payload)
            {
                Ok(resp) => match resp.into_json::<Value>() {
                    Ok(body) => {
                        let idx = body
                            .get("indexed_count")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let skip = body
                            .get("skipped_unchanged")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        Ok(format!("Cortex index: {idx} actualizat, {skip} neschimbat"))
                    }
                    Err(e) => Err(format!("Eroare JSON /api/index: {e}")),
                },
                Err(e) => Err(format!("Eroare /api/index: {e}")),
            };

            let _ = tx.send(ChatWorkerEvent::IndexFinished(res));
            repaint_ctx.request_repaint();
        });
    }

    fn poll_events(&mut self, ctx: &egui::Context) {
        self.init_channel();
        let mut drained = Vec::new();
        let mut disconnected = false;

        if let Some(rx) = &self.rx {
            loop {
                match rx.try_recv() {
                    Ok(ev) => drained.push(ev),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }

        let mut should_load_history_for: Option<i64> = None;

        for ev in drained {
            match ev {
                ChatWorkerEvent::ProjectsLoaded(Ok(list)) => {
                    self.projects = list;
                    if self.selected_project_id.is_none() {
                        if let Some(first) = self.projects.first() {
                            self.selected_project_id = Some(first.id);
                            should_load_history_for = Some(first.id);
                        }
                    }
                }
                ChatWorkerEvent::ProjectsLoaded(Err(err)) => {
                    self.status_note = err;
                }
                ChatWorkerEvent::ProjectResolved(Ok((Some(proj), matched_by))) => {
                    self.selected_project_id = Some(proj.id);

                    if let Some(existing) = self.projects.iter_mut().find(|p| p.id == proj.id) {
                        *existing = proj.clone();
                    } else {
                        self.projects.insert(0, proj.clone());
                    }

                    if let Some(ref root) = self.last_matched_root {
                        let existing_manifest = read_cortex_manifest(root);
                        let git_remote = existing_manifest
                            .git_remote
                            .or_else(|| detect_git_remote(root));
                        write_cortex_manifest(
                            root,
                            proj.id,
                            &proj.name,
                            &proj.project_type,
                            git_remote.as_deref(),
                        );
                    }

                    let reason = matched_by.unwrap_or_else(|| "resolve".to_string());
                    self.status_note = format!("Cortex #{} ({}) • {reason}", proj.id, proj.name);
                    should_load_history_for = Some(proj.id);
                }
                ChatWorkerEvent::ProjectResolved(Ok((None, _))) => {
                    self.status_note =
                        "Folderul nu este legat de un proiect Cortex (apasă Creează în ⚙)".to_string();
                }
                ChatWorkerEvent::ProjectResolved(Err(err)) => {
                    self.status_note = err;
                }
                ChatWorkerEvent::OllamaModelsLoaded(Ok(models)) => {
                    self.ollama_models_loaded = true;
                    self.ollama_models = models;
                }
                ChatWorkerEvent::OllamaModelsLoaded(Err(_err)) => {
                    self.ollama_models_loaded = true;
                }
                ChatWorkerEvent::HistoryLoaded(Ok(msgs)) => {
                    if !msgs.is_empty() {
                        self.messages = msgs;
                    }
                }
                ChatWorkerEvent::HistoryLoaded(Err(err)) => {
                    self.status_note = err;
                }
                ChatWorkerEvent::ChatReply(Ok(reply_msg)) => {
                    if let Some(u) = &reply_msg.usage {
                        self.status_note = u.format_short();
                    }
                    self.messages.push(reply_msg);
                    self.is_loading = false;
                }
                ChatWorkerEvent::ChatReply(Err(err)) => {
                    self.messages.push(ChatMessage {
                        role: ChatRole::Error,
                        content: err,
                        attached_file: None,
                        mentioned_files: Vec::new(),
                        usage: None,
                    });
                    self.is_loading = false;
                }
                ChatWorkerEvent::IndexFinished(Ok(note)) => {
                    self.status_note = note;
                }
                ChatWorkerEvent::IndexFinished(Err(err)) => {
                    self.status_note = err;
                }
            }
        }

        if disconnected && self.is_loading {
            self.is_loading = false;
        }

        if let Some(pid) = should_load_history_for {
            self.load_history_for_project(pid, ctx);
        }
    }

    fn send_prompt(
        &mut self,
        active_file: Option<&ActiveFileContext>,
        project_root: Option<&Path>,
        ctx: &egui::Context,
    ) {
        let prompt = self.input.trim().to_string();
        if prompt.is_empty() || self.is_loading {
            return;
        }
        self.input.clear();

        let mentioned = collect_mentioned_files(&prompt, project_root);
        let mentioned_names: Vec<String> = mentioned.iter().map(|(p, _)| p.clone()).collect();

        let attached_name = if self.include_active_file {
            active_file
                .filter(|f| !f.content.trim().is_empty())
                .map(|f| f.file_name.clone())
        } else {
            None
        };

        self.messages.push(ChatMessage {
            role: ChatRole::User,
            content: prompt.clone(),
            attached_file: attached_name,
            mentioned_files: mentioned_names,
            usage: None,
        });

        let config = self.config.clone();
        let selected_pid = self.selected_project_id;
        let active_payload = if self.include_active_file {
            active_file
                .filter(|f| !f.content.trim().is_empty())
                .map(|f| {
                    json!({
                        "relative_path": f.relative_path,
                        "content": f.content,
                        "sha256": compute_sha256_hex(&f.content)
                    })
                })
        } else {
            None
        };

        let mentioned_payload: Vec<Value> = mentioned
            .into_iter()
            .map(|(rel_path, content)| {
                json!({
                    "relative_path": rel_path,
                    "content": content,
                    "sha256": compute_sha256_hex(&content)
                })
            })
            .collect();

        let mut api_messages = vec![json!({
            "role": "system",
            "content": "You are an expert Rust and software engineering assistant embedded inside the RED code editor. Be concise, accurate, and wrap code snippets in fenced markdown code blocks with the language identifier."
        })];

        let start_idx = self.messages.len().saturating_sub(12);
        let last_idx = self.messages.len() - 1;
        for (idx, msg) in self.messages.iter().enumerate().skip(start_idx) {
            match msg.role {
                ChatRole::User => {
                    let content = if idx == last_idx {
                        if let Some(file) = active_file.filter(|_| self.include_active_file) {
                            if !file.content.trim().is_empty() {
                                let lang = file.extension.as_deref().unwrap_or("");
                                format!(
                                    "Fișier activ: `{}`\n```{}\n{}\n```\n\nCerință:\n{}",
                                    file.file_name, lang, file.content, msg.content
                                )
                            } else {
                                msg.content.clone()
                            }
                        } else {
                            msg.content.clone()
                        }
                    } else {
                        msg.content.clone()
                    };
                    api_messages.push(json!({ "role": "user", "content": content }));
                }
                ChatRole::Assistant => {
                    api_messages.push(json!({ "role": "assistant", "content": msg.content }));
                }
                ChatRole::Error => {}
            }
        }

        let tx = self.sender();
        let repaint_ctx = ctx.clone();
        self.is_loading = true;

        thread::spawn(move || {
            let agent = build_http_agent();
            let event = match config.mode {
                ChatBackendMode::CortexServer => {
                    if let Some(project_id) = selected_pid {
                        let url =
                            format!("{}/api/chat", config.cortex_url.trim_end_matches('/'));
                        let ollama_model_val = if config.cortex_provider == "ollama" {
                            config
                                .cortex_ollama_model
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(Value::from)
                                .unwrap_or(Value::Null)
                        } else {
                            Value::Null
                        };

                        let payload = json!({
                            "project_id": project_id,
                            "message": prompt,
                            "llm_provider": config.cortex_provider,
                            "ollama_model": ollama_model_val,
                            "active_file": active_payload,
                            "mentioned_files": mentioned_payload
                        });

                        let res = match apply_cortex_auth(
                            agent.post(&url).set("Content-Type", "application/json"),
                            &config.cortex_token,
                        )
                        .send_json(payload)
                        {
                            Ok(resp) => match resp.into_json::<Value>() {
                                Ok(body) => {
                                    let usage = TokenUsageInfo::from_json(&body);
                                    body.get("answer")
                                        .and_then(|a| a.as_str())
                                        .map(|s| ChatMessage {
                                            role: ChatRole::Assistant,
                                            content: s.trim().to_string(),
                                            attached_file: None,
                                            mentioned_files: Vec::new(),
                                            usage,
                                        })
                                        .ok_or_else(|| {
                                            format!("Răspuns neașteptat de la Cortex: {body}")
                                        })
                                }
                                Err(e) => Err(format!("Eroare JSON de la Cortex: {e}")),
                            },
                            Err(ureq::Error::Status(code, resp)) => {
                                let detail = resp.into_string().unwrap_or_default();
                                Err(format!("Cortex HTTP {code}: {detail}"))
                            }
                            Err(ureq::Error::Transport(err)) => Err(format!(
                                "Nu mă pot conecta la Cortex ({err}). Verifică URL-ul din ⚙ Settings."
                            )),
                        };
                        ChatWorkerEvent::ChatReply(res)
                    } else {
                        ChatWorkerEvent::ChatReply(Err(
                            "Nu este selectat niciun proiect Cortex. Verifică conexiunea în ⚙ Settings.".to_string(),
                        ))
                    }
                }
                ChatBackendMode::OpenAiCompatible => {
                    let payload = json!({
                        "model": config.model,
                        "messages": api_messages,
                        "temperature": 0.2
                    });

                    let mut req =
                        agent.post(&config.api_url).set("Content-Type", "application/json");
                    if !config.api_key.trim().is_empty() {
                        req = req.set(
                            "Authorization",
                            &format!("Bearer {}", config.api_key.trim()),
                        );
                    }

                    let res = match req.send_json(payload) {
                        Ok(resp) => match resp.into_json::<Value>() {
                            Ok(body) => body["choices"][0]["message"]["content"]
                                .as_str()
                                .map(|s| ChatMessage {
                                    role: ChatRole::Assistant,
                                    content: s.trim().to_string(),
                                    attached_file: None,
                                    mentioned_files: Vec::new(),
                                    usage: None,
                                })
                                .ok_or_else(|| {
                                    format!("Răspuns neașteptat de la server: {body}")
                                }),
                            Err(e) => Err(format!("Eroare la parsarea JSON: {e}")),
                        },
                        Err(ureq::Error::Status(code, resp)) => {
                            let detail = resp.into_string().unwrap_or_default();
                            Err(format!("Eroare HTTP {code}: {detail}"))
                        }
                        Err(ureq::Error::Transport(err)) => Err(format!(
                            "Eroare de conexiune ({err}). Verifică URL-ul din ⚙ Settings."
                        )),
                    };
                    ChatWorkerEvent::ChatReply(res)
                }
            };

            let _ = tx.send(event);
            repaint_ctx.request_repaint();
        });
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        active_file: Option<&ActiveFileContext>,
        project_root: Option<&Path>,
    ) -> (bool, AiAction) {
        self.sync_project_with_root(project_root, ctx);
        self.poll_events(ctx);
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);

        let mut close_panel = false;
        let mut action = AiAction::None;
        let dark_mode = ui.visuals().dark_mode;

        let (user_bg, assistant_bg, code_bg, border_color, accent_color) = if dark_mode {
            (
                Color32::from_rgb(28, 44, 68),
                Color32::from_rgb(24, 28, 36),
                Color32::from_rgb(13, 17, 23),
                Color32::from_gray(55),
                Color32::from_rgb(88, 166, 255),
            )
        } else {
            (
                Color32::from_rgb(225, 238, 255),
                Color32::from_rgb(243, 244, 246),
                Color32::from_rgb(250, 250, 250),
                Color32::from_gray(205),
                Color32::from_rgb(9, 105, 218),
            )
        };

        // 1. Header bar
        ui.horizontal_wrapped(|ui| {
            ui.strong("AI CHAT");
            if self.config.mode == ChatBackendMode::CortexServer {
                if ui
                    .selectable_label(self.config.cortex_provider == "google", "Gemini")
                    .on_hover_text("Folosește Google Gemini")
                    .clicked()
                {
                    self.config.cortex_provider = "google".to_string();
                }
                if ui
                    .selectable_label(self.config.cortex_provider == "ollama", "Ollama")
                    .on_hover_text("Folosește Ollama local")
                    .clicked()
                {
                    self.config.cortex_provider = "ollama".to_string();
                    if self.ollama_models.is_empty() {
                        self.fetch_ollama_models(ctx);
                    }
                }

                if self.config.cortex_provider == "ollama" {
                    let current_model_label = self
                        .config
                        .cortex_ollama_model
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Implicit (.env)");

                    egui::ComboBox::from_id_salt("cortex_ollama_model_header_combo")
                        .selected_text(current_model_label)
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_label(
                                    self.config.cortex_ollama_model.is_none(),
                                    "Implicit (.env)",
                                )
                                .clicked()
                            {
                                self.config.cortex_ollama_model = None;
                            }
                            for m in &self.ollama_models {
                                let is_sel = self.config.cortex_ollama_model.as_deref()
                                    == Some(m.as_str());
                                if ui.selectable_label(is_sel, m).clicked() {
                                    self.config.cortex_ollama_model = Some(m.clone());
                                }
                            }
                        })
                        .response
                        .on_hover_text("Alege modelul Ollama folosit pe server");
                }

            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .small_button("×")
                    .on_hover_text("Ascunde panoul AI (Ctrl+Shift+I)")
                    .clicked()
                {
                    close_panel = true;
                }
                if ui
                    .selectable_label(self.show_settings, "⚙")
                    .on_hover_text("Configurare Cortex Server / API")
                    .clicked()
                {
                    self.show_settings = !self.show_settings;
                }
                if ui
                    .small_button("↻")
                    .on_hover_text("Reîncarcă proiectele, modelele Ollama și istoricul")
                    .clicked()
                {
                    self.last_matched_root = None;
                    self.project_sync_started = false;
                    self.ollama_models_loaded = false;
                    self.sync_project_with_root(project_root, ctx);
                }
                if ui
                    .small_button("+")
                    .on_hover_text("Șterge istoricul conversației")
                    .clicked()
                {
                    self.clear_history();
                }
            });
        });

        ui.separator();

        // 2. Panou setări Cortex Server / Fallback OpenAI
        if self.show_settings {
            egui::Frame::NONE
                .fill(assistant_bg)
                .stroke(Stroke::new(1.0_f32, border_color))
                .corner_radius(6.0)
                .inner_margin(egui::Margin::same(8))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.small("Mod:");
                        if ui
                            .selectable_label(
                                self.config.mode == ChatBackendMode::CortexServer,
                                "Cortex Server",
                            )
                            .clicked()
                        {
                            self.config.mode = ChatBackendMode::CortexServer;
                            self.last_matched_root = None;
                            self.project_sync_started = false;
                            self.sync_project_with_root(project_root, ctx);
                        }
                        if ui
                            .selectable_label(
                                self.config.mode == ChatBackendMode::OpenAiCompatible,
                                "Direct API",
                            )
                            .clicked()
                        {
                            self.config.mode = ChatBackendMode::OpenAiCompatible;
                        }
                    });

                    ui.add_space(4.0);

                    if self.config.mode == ChatBackendMode::CortexServer {
                        ui.small("Cortex URL (local sau HTTPS):");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.config.cortex_url)
                                .desired_width(f32::INFINITY),
                        );

                        ui.small("Bearer Token (CORTEX_API_KEY):");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.config.cortex_token)
                                .password(true)
                                .desired_width(f32::INFINITY),
                        );

                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if ui
                                .button("💾 Salvează în .env")
                                .on_hover_text(
                                    "Scrie CORTEX_URL și CORTEX_API_KEY în .env și reconectează",
                                )
                                .clicked()
                            {
                                self.save_cortex_settings_to_dotenv();
                                self.last_matched_root = None;
                                self.project_sync_started = false;
                                self.ollama_models_loaded = false;
                                self.sync_project_with_root(project_root, ctx);
                            }
                        });

                        let selected_model_label = self
                            .config
                            .cortex_ollama_model
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .unwrap_or("Implicit (.env)");

                        egui::ComboBox::from_id_salt("cortex_ollama_model_settings_combo")
                            .selected_text(selected_model_label)
                            .width(ui.available_width())
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_label(
                                        self.config.cortex_ollama_model.is_none(),
                                        "Implicit (.env)",
                                    )
                                    .clicked()
                                {
                                    self.config.cortex_ollama_model = None;
                                }
                                for model_name in &self.ollama_models {
                                    let checked = self.config.cortex_ollama_model.as_deref()
                                        == Some(model_name.as_str());
                                    if ui.selectable_label(checked, model_name).clicked() {
                                        self.config.cortex_ollama_model = Some(model_name.clone());
                                    }
                                }
                            });

                        let mut model_input = self
                            .config
                            .cortex_ollama_model
                            .clone()
                            .unwrap_or_default();
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut model_input)
                                    .hint_text("Sau scrie manual modelul (gol = implicit .env)")
                                    .desired_width(f32::INFINITY),
                            )
                            .changed()
                        {
                            let trimmed = model_input.trim().to_string();
                            self.config.cortex_ollama_model = if trimmed.is_empty() {
                                None
                            } else {
                                Some(trimmed)
                            };
                        }

                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.small("Proiect Cortex:");
                            if ui
                                .small_button("Leagă / Creează")
                                .on_hover_text(
                                    "Rezolvă sau creează proiectul în Cortex și salvează .cortex.toml",
                                )
                                .clicked()
                            {
                                self.resolve_current_project(project_root, true, ctx);
                            }
                        });

                        let current_label = self
                            .projects
                            .iter()
                            .find(|p| Some(p.id) == self.selected_project_id)
                            .map(|p| format!("#{} — {} [{}]", p.id, p.name, p.project_type))
                            .unwrap_or_else(|| {
                                if self.projects.is_empty() {
                                    "Niciun proiect încărcat (apasă ↻)".to_string()
                                } else {
                                    "Selectează proiectul".to_string()
                                }
                            });

                        let mut project_to_load = None;
                        egui::ComboBox::from_id_salt("cortex_project_combo")
                            .selected_text(current_label)
                            .width(ui.available_width())
                            .show_ui(ui, |ui| {
                                for p in &self.projects {
                                    let label =
                                        format!("#{} — {} [{}]", p.id, p.name, p.project_type);
                                    if ui
                                        .selectable_value(
                                            &mut self.selected_project_id,
                                            Some(p.id),
                                            label,
                                        )
                                        .clicked()
                                    {
                                        project_to_load = Some(p.id);
                                    }
                                }
                            });
                        if let Some(project_id) = project_to_load {
                            if let Some(root) = project_root {
                                if let Some(proj) =
                                    self.projects.iter().find(|p| p.id == project_id)
                                {
                                    let existing = read_cortex_manifest(root);
                                    let gr = existing
                                        .git_remote
                                        .or_else(|| detect_git_remote(root));
                                    write_cortex_manifest(
                                        root,
                                        proj.id,
                                        &proj.name,
                                        &proj.project_type,
                                        gr.as_deref(),
                                    );
                                }
                            }
                            self.load_history_for_project(project_id, ctx);
                        }

                        let mut manual_pid = self
                            .selected_project_id
                            .map(|id| id.to_string())
                            .unwrap_or_default();
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut manual_pid)
                                    .hint_text("Sau ID proiect manual (ex. 3)")
                                    .desired_width(f32::INFINITY),
                            )
                            .changed()
                        {
                            if let Ok(id) = manual_pid.trim().parse::<i64>() {
                                if id > 0 {
                                    self.selected_project_id = Some(id);
                                    self.load_history_for_project(id, ctx);
                                }
                            }
                        }
                    } else {
                        ui.small("Endpoint URL:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.config.api_url)
                                .desired_width(f32::INFINITY),
                        );
                        ui.small("Model:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.config.model)
                                .desired_width(f32::INFINITY),
                        );
                        ui.small("API Key:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.config.api_key)
                                .password(true)
                                .desired_width(f32::INFINITY),
                        );
                    }
                });

            ui.add_space(4.0);
            ui.separator();
        }

        // 3. Mesaje
        let composer_reserved_height = 118.0;
        let scroll_height = (ui.available_height() - composer_reserved_height).max(90.0);

        egui::ScrollArea::vertical()
            .id_salt("ai_chat_messages_scroll")
            .min_scrolled_height(scroll_height)
            .max_height(scroll_height)
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());

                for msg in &self.messages {
                    let (sender, bubble_bg) = match msg.role {
                        ChatRole::User => ("Tu", user_bg),
                        ChatRole::Assistant => ("Cortex", assistant_bg),
                        ChatRole::Error => ("Eroare", Color32::from_rgb(120, 35, 35)),
                    };

                    egui::Frame::NONE
                        .fill(bubble_bg)
                        .stroke(Stroke::new(1.0_f32, border_color))
                        .corner_radius(6.0)
                        .inner_margin(egui::Margin::same(8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());

                            ui.horizontal_wrapped(|ui| {
                                ui.strong(sender);
                                if let Some(file_name) = &msg.attached_file {
                                    ui.weak(format!("• 📄 {file_name}"));
                                }
                                for mf in &msg.mentioned_files {
                                    ui.weak(format!("• @{mf}"));
                                }
                            });

                            ui.add_space(4.0);

                            if msg.role == ChatRole::Error {
                                ui.colored_label(Color32::from_rgb(255, 190, 190), &msg.content);
                                return;
                            }

                            for block in parse_message_blocks(&msg.content) {
                                match block {
                                    MessageBlock::Text(text) => {
                                        ui.add(egui::Label::new(text).selectable(true));
                                        ui.add_space(4.0);
                                    }
                                    MessageBlock::Code { lang, code } => {
                                        egui::Frame::NONE
                                            .fill(code_bg)
                                            .stroke(Stroke::new(1.0_f32, border_color))
                                            .corner_radius(4.0)
                                            .inner_margin(egui::Margin::same(6))
                                            .show(ui, |ui| {
                                                ui.set_width(ui.available_width());

                                                ui.horizontal(|ui| {
                                                    let title = if lang.is_empty() {
                                                        "code"
                                                    } else {
                                                        lang.as_str()
                                                    };
                                                    ui.small(
                                                        RichText::new(title).color(accent_color),
                                                    );

                                                    ui.with_layout(
                                                        egui::Layout::right_to_left(
                                                            egui::Align::Center,
                                                        ),
                                                        |ui| {
                                                            if ui
                                                                .small_button("Copy")
                                                                .on_hover_text("Copiază codul")
                                                                .clicked()
                                                            {
                                                                ctx.copy_text(code.clone());
                                                            }
                                                            if ui
                                                                .small_button("Insert")
                                                                .on_hover_text(
                                                                    "Inserează în tab-ul activ",
                                                                )
                                                                .clicked()
                                                            {
                                                                action =
                                                                    AiAction::InsertCode(code.clone());
                                                            }
                                                            if ui
                                                                .small_button("Apply")
                                                                .on_hover_text(
                                                                    "Înlocuiește conținutul fișierului activ",
                                                                )
                                                                .clicked()
                                                            {
                                                                action = AiAction::ReplaceFile(
                                                                    code.clone(),
                                                                );
                                                            }
                                                        },
                                                    );
                                                });

                                                ui.separator();

                                                egui::ScrollArea::horizontal()
                                                    .id_salt((&code, msg.content.len()))
                                                    .show(ui, |ui| {
                                                        ui.add(
                                                            egui::Label::new(
                                                                RichText::new(&code).font(
                                                                    FontId::monospace(12.5),
                                                                ),
                                                            )
                                                            .selectable(true),
                                                        );
                                                    });
                                            });
                                        ui.add_space(4.0);
                                    }
                                }
                            }

                            if let Some(usage) = &msg.usage {
                                ui.add_space(2.0);
                                ui.small(RichText::new(usage.format_short()).weak());
                            }
                        });

                    ui.add_space(6.0);
                }

                if self.is_loading {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.weak("Cortex procesează cererea...");
                    });
                }
            });

        ui.separator();

        // 4. Composer
        let context_label = match active_file {
            Some(f) => format!("Atașează fișierul activ ({})", f.file_name),
            None => "Atașează fișierul activ".to_string(),
        };
        ui.checkbox(&mut self.include_active_file, context_label);

        let mut send_requested = false;
        if self.input_focused
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter))
        {
            send_requested = true;
        }

        let input_resp = ui.add(
            egui::TextEdit::multiline(&mut self.input)
                .desired_rows(2)
                .desired_width(f32::INFINITY)
                .hint_text("Întreabă Cortex... (folosește @fisier; Enter = trimite)"),
        );

        if self.focus_input_next_frame {
            input_resp.request_focus();
            self.focus_input_next_frame = false;
        }
        self.input_focused = input_resp.has_focus();

        ui.horizontal(|ui| {
            let active_info = if self.config.mode == ChatBackendMode::CortexServer {
                if self.config.cortex_provider == "ollama" {
                    let m = self
                        .config
                        .cortex_ollama_model
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("default");
                    format!("ollama ({m}) • {}", self.status_note)
                } else {
                    format!("{} • {}", self.config.cortex_provider, self.status_note)
                }
            } else {
                self.config.model.clone()
            };
            ui.small(RichText::new(active_info).weak());

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let can_send = !self.is_loading && !self.input.trim().is_empty();
                if ui
                    .add_enabled(can_send, egui::Button::new("Send"))
                    .clicked()
                {
                    send_requested = true;
                }
            });
        });

        if send_requested {
            self.send_prompt(active_file, project_root, ctx);
            input_resp.request_focus();
        }

        (close_panel, action)
    }

    fn save_cortex_settings_to_dotenv(&mut self) {
                    let url = self.config.cortex_url.trim().to_string();
                    let token = self.config.cortex_token.trim().to_string();
                    let provider = self.config.cortex_provider.trim().to_string();
                    let ollama_model = self
                        .config
                        .cortex_ollama_model
                        .as_deref()
                        .map(str::trim)
                        .unwrap_or("")
                        .to_string();

                    let updates = [
                        ("CORTEX_URL", url.as_str()),
                        ("CORTEX_API_KEY", token.as_str()),
                        ("CORTEX_PROVIDER", provider.as_str()),
                        ("CORTEX_OLLAMA_MODEL", ollama_model.as_str()),
                    ];

                    match upsert_dotenv_keys(Path::new(".env"), &updates) {
                        Ok(()) => {
                            self.status_note = "Salvat în .env".to_string();
                        }
                        Err(err) => {
                            self.status_note = err;
                        }
                    }
                }
}