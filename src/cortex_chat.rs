use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use cortex_core::types::{ProjectDto, RemoteFilePayload, TokenUsageDto};
use cortex_core::CortexEngine;
use eframe::egui::{self, Color32, FontId, RichText, Stroke};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::ai_chat::{ActiveFileContext, AiAction, ChatMessage, ChatRole, TokenUsageInfo};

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
            "name" if !val.is_empty() => m.name = Some(val),
            "project_type" if !val.is_empty() => m.project_type = Some(val),
            "git_remote" if !val.is_empty() => m.git_remote = Some(normalize_git_remote(&val)),
            _ => {}
        }
    }
    m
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

        for (idx, (target_key, target_val)) in updates.iter().enumerate() {
            if key == *target_key {
                *line = format!("{target_key}={target_val}");
                handled[idx] = true;
                break;
            }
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
                            ".git" | "target" | "node_modules" | "build" | ".idea" | ".vscode"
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

fn token_usage_from_dto(dto: &TokenUsageDto) -> Option<TokenUsageInfo> {
    if dto.prompt_tokens.is_none()
        && dto.candidates_tokens.is_none()
        && dto.total_tokens.is_none()
    {
        return None;
    }
    Some(TokenUsageInfo {
        prompt_tokens: dto.prompt_tokens.map(u64::from),
        candidates_tokens: dto.candidates_tokens.map(u64::from),
        total_tokens: dto.total_tokens.map(u64::from),
    })
}

fn format_usage_short(u: &TokenUsageInfo) -> String {
    format!(
        "tokeni: prompt={}, răspuns={}, total={}",
        u.prompt_tokens.unwrap_or(0),
        u.candidates_tokens.unwrap_or(0),
        u.total_tokens.unwrap_or(0),
    )
}

#[derive(Clone)]
struct LocalCortexConfig {
    database_url: String,
    provider: String,
    ollama_model: Option<String>,
}

impl Default for LocalCortexConfig {
    fn default() -> Self {
        let _ = dotenvy::dotenv();
        let database_url = std::env::var("DATABASE_URL").unwrap_or_default();
        let provider =
            std::env::var("CORTEX_PROVIDER").unwrap_or_else(|_| "google".to_string());
        let ollama_model = std::env::var("CORTEX_OLLAMA_MODEL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        Self {
            database_url,
            provider,
            ollama_model,
        }
    }
}

enum LocalWorkerEvent {
    EngineConnected(Result<CortexEngine, String>),
    ProjectsLoaded(Result<Vec<ProjectDto>, String>),
    ProjectResolved(Result<Option<ProjectDto>, String>),
    OllamaModelsLoaded(Result<Vec<String>, String>),
    HistoryLoaded(Result<Vec<ChatMessage>, String>),
    ChatReply(Result<ChatMessage, String>),
    IndexFinished(Result<String, String>),
}

pub struct CortexChatPanel {
    rt: Arc<tokio::runtime::Runtime>,
    engine: Option<CortexEngine>,
    connecting: bool,
    messages: Vec<ChatMessage>,
    input: String,
    include_active_file: bool,
    show_settings: bool,
    config: LocalCortexConfig,
    projects: Vec<ProjectDto>,
    selected_project_id: Option<i64>,
    ollama_models: Vec<String>,
    ollama_models_loaded: bool,
    last_matched_root: Option<PathBuf>,
    project_sync_started: bool,
    pub status_note: String,
    tx: Option<Sender<LocalWorkerEvent>>,
    rx: Option<Receiver<LocalWorkerEvent>>,
    is_loading: bool,
    input_focused: bool,
    focus_input_next_frame: bool,
}



impl Default for CortexChatPanel {
    fn default() -> Self {
        let rt = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("Tokio runtime pentru CortexChatPanel"),
        );

        let mut panel = Self {
            rt,
            engine: None,
            connecting: false,
            messages: vec![ChatMessage {
                role: ChatRole::Assistant,
                content: "Salut! Sunt **Cortex Local** (integrat nativ în RED prin `cortex_core`, direct pe aceleași foldere și PostgreSQL `pgvector`). Poți folosi `@nume_fisier` și comuta între **Gemini** și **Ollama**.".to_string(),
                attached_file: None,
                mentioned_files: Vec::new(),
                usage: None,
            }],
            input: String::new(),
            include_active_file: true,
            show_settings: false,
            config: LocalCortexConfig::default(),
            projects: Vec::new(),
            selected_project_id: None,
            ollama_models: Vec::new(),
            ollama_models_loaded: false,
            last_matched_root: None,
            project_sync_started: false,
            status_note: "Cortex Local: neconectat".to_string(),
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

impl CortexChatPanel {
    fn init_channel(&mut self) {
        if self.tx.is_none() || self.rx.is_none() {
            let (tx, rx) = mpsc::channel();
            self.tx = Some(tx);
            self.rx = Some(rx);
        }
    }

    fn sender(&mut self) -> Sender<LocalWorkerEvent> {
        self.init_channel();
        self.tx.clone().expect("channel initialized")
    }

    pub fn request_focus(&mut self) {
        self.focus_input_next_frame = true;
    }

    fn ensure_connected(&mut self, ctx: &egui::Context) {
        if self.engine.is_some() || self.connecting {
            return;
        }
        self.connecting = true;
        self.status_note = "Cortex Local: se conectează la PostgreSQL...".to_string();

        let rt = self.rt.clone();
        let db_url = if self.config.database_url.trim().is_empty() {
            None
        } else {
            Some(self.config.database_url.trim().to_string())
        };
        let tx = self.sender();
        let repaint_ctx = ctx.clone();

        thread::spawn(move || {
            let res = rt.block_on(async move {
                CortexEngine::connect(db_url.as_deref())
                    .await
                    .map_err(|e| format!("Eroare conectare DB: {e}"))
            });
            let _ = tx.send(LocalWorkerEvent::EngineConnected(res));
            repaint_ctx.request_repaint();
        });
    }

    pub fn fetch_ollama_models(&mut self, ctx: &egui::Context) {
        let tx = self.sender();
        let repaint_ctx = ctx.clone();

        thread::spawn(move || {
            let base = std::env::var("OLLAMA_HOST")
                .or_else(|_| std::env::var("OLLAMA_URL"))
                .unwrap_or_else(|_| "http://localhost:11434".to_string());
            let url = format!("{}/api/tags", base.trim_end_matches('/'));

            let agent = ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(3))
                .timeout_read(Duration::from_secs(10))
                .build();

            let res = match agent.get(&url).call() {
                Ok(resp) => match resp.into_json::<Value>() {
                    Ok(body) => {
                        let mut out = Vec::new();
                        if let Some(arr) = body.get("models").and_then(|v| v.as_array()) {
                            for item in arr {
                                if let Some(name) = item
                                    .get("name")
                                    .or_else(|| item.get("model"))
                                    .and_then(|v| v.as_str())
                                {
                                    out.push(name.to_string());
                                }
                            }
                        }
                        Ok(out)
                    }
                    Err(e) => Err(format!("Eroare JSON Ollama tags: {e}")),
                },
                Err(e) => Err(format!("Ollama indisponibil: {e}")),
            };

            let _ = tx.send(LocalWorkerEvent::OllamaModelsLoaded(res));
            repaint_ctx.request_repaint();
        });
    }

    pub fn fetch_projects_list(&mut self, ctx: &egui::Context) {
        let Some(engine) = self.engine.clone() else {
            return;
        };
        let rt = self.rt.clone();
        let tx = self.sender();
        let repaint_ctx = ctx.clone();

        thread::spawn(move || {
            let res = rt.block_on(async move {
                engine
                    .list_projects()
                    .await
                    .map_err(|e| format!("Eroare listare proiecte: {e}"))
            });

            let _ = tx.send(LocalWorkerEvent::ProjectsLoaded(res));
            repaint_ctx.request_repaint();
        });
    }

    pub fn resolve_current_project(
        &mut self,
        project_root: Option<&Path>,
        create_if_missing: bool,
        ctx: &egui::Context,
    ) {
        let Some(engine) = self.engine.clone() else {
            return;
        };

        let manifest = project_root.map(read_cortex_manifest).unwrap_or_default();
        let folder_name = project_root
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .map(|s| s.to_string());
        let root_buf = project_root.map(|p| p.to_path_buf());
        let git_remote = manifest
            .git_remote
            .or_else(|| project_root.and_then(detect_git_remote));
        let pid = manifest.project_id.or(self.selected_project_id);
        let name = manifest.name.or(folder_name);
        let ptype = manifest.project_type.or_else(|| Some("code".to_string()));

        let rt = self.rt.clone();
        let tx = self.sender();
        let repaint_ctx = ctx.clone();

        thread::spawn(move || {
            let res = rt.block_on(async move {
                engine
                    .resolve_or_create_project(
                        pid,
                        name.as_deref(),
                        root_buf.as_deref(),
                        git_remote.as_deref(),
                        ptype.as_deref(),
                        create_if_missing,
                    )
                    .await
                    .map_err(|e| format!("Eroare resolve project: {e}"))
            });

            let _ = tx.send(LocalWorkerEvent::ProjectResolved(res));
            repaint_ctx.request_repaint();
        });
    }

    pub fn load_history_for_project(&mut self, project_id: i64, ctx: &egui::Context) {
        let Some(engine) = self.engine.clone() else {
            return;
        };
        let rt = self.rt.clone();
        let tx = self.sender();
        let repaint_ctx = ctx.clone();

        thread::spawn(move || {
            let res = rt.block_on(async move {
                let entries = engine
                    .load_history(project_id, 20)
                    .await
                    .map_err(|e| format!("Eroare încărcare istoric: {e}"))?;

                let msgs = entries
                    .into_iter()
                    .map(|entry| ChatMessage {
                        role: if entry.role == "user" {
                            ChatRole::User
                        } else {
                            ChatRole::Assistant
                        },
                        content: entry.content,
                        attached_file: None,
                        mentioned_files: Vec::new(),
                        usage: None,
                    })
                    .collect();

                Ok(msgs)
            });

            let _ = tx.send(LocalWorkerEvent::HistoryLoaded(res));
            repaint_ctx.request_repaint();
        });
    }

    pub fn clear_history(&mut self) {
        self.messages.clear();
        if let (Some(engine), Some(pid)) = (self.engine.clone(), self.selected_project_id) {
            let rt = self.rt.clone();
            thread::spawn(move || {
                rt.block_on(async move {
                    let _ = engine.clear_history(pid).await;
                });
            });
        }
    }

    pub fn reindex_full_project(&mut self, ctx: &egui::Context) {
        let (Some(engine), Some(project_id)) = (self.engine.clone(), self.selected_project_id)
        else {
            self.status_note = "Selectează mai întâi un proiect.".to_string();
            return;
        };

        self.status_note = "Se reindexează proiectul pe HDD...".to_string();
        let rt = self.rt.clone();
        let tx = self.sender();
        let repaint_ctx = ctx.clone();

        thread::spawn(move || {
            let res = rt.block_on(async move {
                engine
                    .index_project_dir(project_id)
                    .await
                    .map(|_| format!("Proiect #{project_id} reindexat complet de pe HDD!"))
                    .map_err(|e| format!("Eroare reindexare: {e}"))
            });
            let _ = tx.send(LocalWorkerEvent::IndexFinished(res));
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
        let (Some(engine), Some(project_id)) = (self.engine.clone(), self.selected_project_id)
        else {
            return;
        };

        let rel_path = to_relative_path(project_root, file_path);
        let payload = RemoteFilePayload {
            relative_path: rel_path,
            content: content.to_string(),
            sha256: Some(compute_sha256_hex(content)),
        };

        let rt = self.rt.clone();
        let tx = self.sender();
        let repaint_ctx = ctx.clone();

        thread::spawn(move || {
            let res = rt.block_on(async move {
                engine
                    .index_files(project_id, &[payload])
                    .await
                    .map(|stats| {
                        format!(
                            "Cortex Local index: {} actualizat, {} neschimbat",
                            stats.indexed_count, stats.skipped_unchanged
                        )
                    })
                    .map_err(|e| format!("Eroare indexare fișier: {e}"))
            });

            let _ = tx.send(LocalWorkerEvent::IndexFinished(res));
            repaint_ctx.request_repaint();
        });
    }

    pub fn sync_project_with_root(&mut self, project_root: Option<&Path>, ctx: &egui::Context) {
        self.ensure_connected(ctx);
        if self.engine.is_none() {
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

    fn poll_events(&mut self, project_root: Option<&Path>, ctx: &egui::Context) {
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
                LocalWorkerEvent::EngineConnected(Ok(eng)) => {
                    self.connecting = false;
                    self.engine = Some(eng);
                    self.status_note = "Conectat la PostgreSQL".to_string();
                    self.fetch_ollama_models(ctx);
                    self.fetch_projects_list(ctx);
                    self.resolve_current_project(project_root, false, ctx);
                }
                LocalWorkerEvent::EngineConnected(Err(err)) => {
                    self.connecting = false;
                    self.status_note = err;
                }
                LocalWorkerEvent::ProjectsLoaded(Ok(list)) => {
                    self.projects = list;
                    if self.selected_project_id.is_none() {
                        if let Some(first) = self.projects.first() {
                            self.selected_project_id = Some(first.id);
                            should_load_history_for = Some(first.id);
                        }
                    }
                }
                LocalWorkerEvent::ProjectsLoaded(Err(err)) => {
                    self.status_note = err;
                }
                LocalWorkerEvent::ProjectResolved(Ok(Some(proj))) => {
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

                    self.status_note = format!("Local #{} ({})", proj.id, proj.name);
                    should_load_history_for = Some(proj.id);
                }
                LocalWorkerEvent::ProjectResolved(Ok(None)) => {
                    self.status_note =
                        "Folder nelegat de un proiect (apasă Leagă / Creează în ⚙)".to_string();
                }
                LocalWorkerEvent::ProjectResolved(Err(err)) => {
                    self.status_note = err;
                }
                LocalWorkerEvent::OllamaModelsLoaded(Ok(models)) => {
                    self.ollama_models_loaded = true;
                    self.ollama_models = models;
                }
                LocalWorkerEvent::OllamaModelsLoaded(Err(_)) => {
                    self.ollama_models_loaded = true;
                }
                LocalWorkerEvent::HistoryLoaded(Ok(msgs)) => {
                    if !msgs.is_empty() {
                        self.messages = msgs;
                    }
                }
                LocalWorkerEvent::HistoryLoaded(Err(err)) => {
                    self.status_note = err;
                }
                LocalWorkerEvent::ChatReply(Ok(reply_msg)) => {
                    if let Some(u) = &reply_msg.usage {
                        self.status_note = format_usage_short(u);
                    }
                    self.messages.push(reply_msg);
                    self.is_loading = false;
                }
                LocalWorkerEvent::ChatReply(Err(err)) => {
                    self.messages.push(ChatMessage {
                        role: ChatRole::Error,
                        content: err,
                        attached_file: None,
                        mentioned_files: Vec::new(),
                        usage: None,
                    });
                    self.is_loading = false;
                }
                LocalWorkerEvent::IndexFinished(Ok(note)) => {
                    self.status_note = note;
                }
                LocalWorkerEvent::IndexFinished(Err(err)) => {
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

        let Some(engine) = self.engine.clone() else {
            self.messages.push(ChatMessage {
                role: ChatRole::Error,
                content: "Motorul local Cortex nu este conectat la PostgreSQL. Verifică DATABASE_URL în ⚙.".to_string(),
                attached_file: None,
                mentioned_files: Vec::new(),
                usage: None,
            });
            return;
        };

        let Some(project_id) = self.selected_project_id else {
            self.messages.push(ChatMessage {
                role: ChatRole::Error,
                content: "Niciun proiect selectat. Deschide un folder sau apasă 'Leagă / Creează' în ⚙.".to_string(),
                attached_file: None,
                mentioned_files: Vec::new(),
                usage: None,
            });
            return;
        };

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

        let active_payload = if self.include_active_file {
            active_file
                .filter(|f| !f.content.trim().is_empty())
                .map(|f| RemoteFilePayload {
                    relative_path: f.relative_path.clone(),
                    content: f.content.clone(),
                    sha256: Some(compute_sha256_hex(&f.content)),
                })
        } else {
            None
        };

        let mentioned_payload: Vec<RemoteFilePayload> = mentioned
            .into_iter()
            .map(|(rel_path, content)| RemoteFilePayload {
                relative_path: rel_path,
                sha256: Some(compute_sha256_hex(&content)),
                content,
            })
            .collect();

        let provider = self.config.provider.clone();
        let ollama_model = if provider == "ollama" {
            self.config
                .ollama_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        } else {
            None
        };

        let rt = self.rt.clone();
        let tx = self.sender();
        let repaint_ctx = ctx.clone();
        self.is_loading = true;

        thread::spawn(move || {
            let res = rt.block_on(async move {
                engine
                    .ask(
                        project_id,
                        &prompt,
                        &provider,
                        ollama_model,
                        active_payload,
                        mentioned_payload,
                    )
                    .await
                    .map(|reply| ChatMessage {
                        role: ChatRole::Assistant,
                        content: reply.answer.trim().to_string(),
                        attached_file: None,
                        mentioned_files: Vec::new(),
                        usage: token_usage_from_dto(&reply.usage),
                    })
                    .map_err(|e| format!("Eroare Cortex Local: {e}"))
            });

            let _ = tx.send(LocalWorkerEvent::ChatReply(res));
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
        self.poll_events(project_root, ctx);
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
            ui.strong("CORTEX LOCAL");
            if ui
                .selectable_label(self.config.provider == "google", "Gemini")
                .on_hover_text("Folosește Google Gemini")
                .clicked()
            {
                self.config.provider = "google".to_string();
            }
            if ui
                .selectable_label(self.config.provider == "ollama", "Ollama")
                .on_hover_text("Folosește Ollama local")
                .clicked()
            {
                self.config.provider = "ollama".to_string();
                if self.ollama_models.is_empty() {
                    self.fetch_ollama_models(ctx);
                }
            }

            if self.config.provider == "ollama" {
                let current_model_label = self
                    .config
                    .ollama_model
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Implicit (.env)");

                egui::ComboBox::from_id_salt("local_cortex_ollama_model_header_combo")
                    .selected_text(current_model_label)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(
                                self.config.ollama_model.is_none(),
                                "Implicit (.env)",
                            )
                            .clicked()
                        {
                            self.config.ollama_model = None;
                        }
                        for m in &self.ollama_models {
                            let is_sel =
                                self.config.ollama_model.as_deref() == Some(m.as_str());
                            if ui.selectable_label(is_sel, m).clicked() {
                                self.config.ollama_model = Some(m.clone());
                            }
                        }
                    })
                    .response
                    .on_hover_text("Alege modelul Ollama local");
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .small_button("×")
                    .on_hover_text("Ascunde panoul Cortex Local (Ctrl+Shift+C)")
                    .clicked()
                {
                    close_panel = true;
                }
                if ui
                    .selectable_label(self.show_settings, "⚙")
                    .on_hover_text("Setări PostgreSQL / Proiect Local")
                    .clicked()
                {
                    self.show_settings = !self.show_settings;
                }
                if ui
                    .small_button("↻")
                    .on_hover_text("Reîncarcă proiectele și istoricul")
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

        // 2. Panou setări Cortex Local
        if self.show_settings {
            egui::Frame::NONE
                .fill(assistant_bg)
                .stroke(Stroke::new(1.0_f32, border_color))
                .corner_radius(6.0)
                .inner_margin(egui::Margin::same(8))
                .show(ui, |ui| {
                    ui.small("PostgreSQL DATABASE_URL:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.config.database_url)
                            .password(true)
                            .desired_width(f32::INFINITY),
                    );

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if ui
                            .button("💾 Salvează & Reconectează")
                            .on_hover_text("Salvează în .env și reconectează CortexEngine")
                            .clicked()
                        {
                            self.save_settings_to_dotenv();
                            self.engine = None;
                            self.connecting = false;
                            self.project_sync_started = false;
                            self.ensure_connected(ctx);
                        }
                        if ui
                            .button("🔄 Reindexează Proiect")
                            .on_hover_text("Scanează și indexează tot folderul de pe HDD")
                            .clicked()
                        {
                            self.reindex_full_project(ctx);
                        }
                    });

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.small("Proiect Local:");
                        if ui
                            .small_button("Leagă / Creează")
                            .on_hover_text(
                                "Rezolvă sau creează proiectul în DB pe folderul curent",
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
                                "Niciun proiect găsit".to_string()
                            } else {
                                "Selectează proiectul".to_string()
                            }
                        });

                    let mut project_to_load = None;
                    egui::ComboBox::from_id_salt("local_cortex_project_combo")
                        .selected_text(current_label)
                        .width(ui.available_width())
                        .show_ui(ui, |ui| {
                            for p in &self.projects {
                                let label = format!("#{} — {} [{}]", p.id, p.name, p.project_type);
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
                            if let Some(proj) = self.projects.iter().find(|p| p.id == project_id) {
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
                });

            ui.add_space(4.0);
            ui.separator();
        }

        // 3. Mesaje
        let composer_reserved_height = 118.0;
        let scroll_height = (ui.available_height() - composer_reserved_height).max(90.0);

        egui::ScrollArea::vertical()
            .id_salt("local_cortex_messages_scroll")
            .min_scrolled_height(scroll_height)
            .max_height(scroll_height)
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());

                for msg in &self.messages {
                    let (sender, bubble_bg) = match msg.role {
                        ChatRole::User => ("Tu", user_bg),
                        ChatRole::Assistant => ("Cortex Local", assistant_bg),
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
                                ui.small(RichText::new(format_usage_short(usage)).weak());
                            }
                        });

                    ui.add_space(6.0);
                }

                if self.is_loading {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.weak("Cortex Local procesează cererea...");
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
                .hint_text("Întreabă Cortex Local... (folosește @fisier; Enter = trimite)"),
        );

        if self.focus_input_next_frame {
            input_resp.request_focus();
            self.focus_input_next_frame = false;
        }
        self.input_focused = input_resp.has_focus();

        ui.horizontal(|ui| {
            let active_info = if self.config.provider == "ollama" {
                let m = self
                    .config
                    .ollama_model
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("default");
                format!("ollama ({m}) • {}", self.status_note)
            } else {
                format!("{} • {}", self.config.provider, self.status_note)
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

    fn save_settings_to_dotenv(&mut self) {
        let db_url = self.config.database_url.trim().to_string();
        let provider = self.config.provider.trim().to_string();
        let ollama_model = self
            .config
            .ollama_model
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .to_string();

        let updates = [
            ("DATABASE_URL", db_url.as_str()),
            ("CORTEX_PROVIDER", provider.as_str()),
            ("CORTEX_OLLAMA_MODEL", ollama_model.as_str()),
        ];

        match upsert_dotenv_keys(Path::new(".env"), &updates) {
            Ok(()) => self.status_note = "Salvat în .env".to_string(),
            Err(err) => self.status_note = err,
        }
    }

    pub fn projects(&self) -> &[ProjectDto] {
        &self.projects
    }

    pub fn selected_project_id(&self) -> Option<i64> {
        self.selected_project_id
    }

    /// Creează (sau leagă) proiectul pentru `folder` și pornește indexarea completă.
    pub fn create_and_index_project(&mut self, folder: &Path, ctx: &egui::Context) {
        self.ensure_connected(ctx);
        let Some(engine) = self.engine.clone() else {
            self.status_note = "Nu sunt conectat la PostgreSQL.".to_string();
            return;
        };

        let folder_buf = folder.to_path_buf();
        let name = folder
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("project")
            .to_string();
        let git_remote = detect_git_remote(folder);

        self.last_matched_root = Some(folder_buf.clone());
        self.project_sync_started = true;
        self.status_note = format!("Se creează și se indexează '{name}'...");

        let rt = self.rt.clone();
        let tx = self.sender();
        let repaint_ctx = ctx.clone();

        thread::spawn(move || {
            let res = rt.block_on(async move {
                let proj_opt = engine
                    .resolve_or_create_project(
                        None,
                        Some(&name),
                        Some(&folder_buf),
                        git_remote.as_deref(),
                        Some("code"),
                        true,
                    )
                    .await
                    .map_err(|e| format!("Eroare creare proiect: {e}"))?;

                if let Some(ref proj) = proj_opt {
                    let _ = engine.index_project_dir(proj.id).await;
                }
                Ok(proj_opt)
            });

            let _ = tx.send(LocalWorkerEvent::ProjectResolved(res));
            repaint_ctx.request_repaint();
        });
    }

    /// Selectează un proiect existent din DB, actualizează `root_path` dacă i-ai dat un folder și încarcă istoricul.
    pub fn select_existing_project(
        &mut self,
        project_id: i64,
        folder: Option<&Path>,
        ctx: &egui::Context,
    ) {
        self.selected_project_id = Some(project_id);
        if let Some(f) = folder {
            self.last_matched_root = Some(f.to_path_buf());
            self.project_sync_started = true;

            if let Some(engine) = self.engine.clone() {
                let f_buf = f.to_path_buf();
                let rt = self.rt.clone();
                let tx = self.sender();
                let repaint_ctx = ctx.clone();

                thread::spawn(move || {
                    let res = rt.block_on(async move {
                        engine
                            .update_project_root(project_id, &f_buf)
                            .await
                            .map(Some)
                            .map_err(|e| format!("Eroare actualizare root_path: {e}"))
                    });
                    let _ = tx.send(LocalWorkerEvent::ProjectResolved(res));
                    repaint_ctx.request_repaint();
                });
                return;
            }
        }
        self.load_history_for_project(project_id, ctx);
    }
}