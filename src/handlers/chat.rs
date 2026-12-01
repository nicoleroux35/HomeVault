/* =============================================================================
 * File          : chat.rs
 * Author        : Nicolas Le Roux
 * Created       : 28/09/2026
 * Last modified : 10/10/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   AI-assistant endpoints proxying the local Ollama service: send a
 *   message (blocking) or stream the reply token-by-token over SSE, list
 *   installed models, and pull new models (admin — multi-gigabyte
 *   download). The system prompt follows the user's UI language and is
 *   enriched with knowledge-base context when the RAG index is available;
 *   the active model lives in a process-wide setting.
 *
 * Dependencies:
 *   - axum (>= 0.8)
 *   - futures-util
 *   - once_cell
 *   - parking_lot (>= 0.12)
 *   - reqwest
 *   - serde (>= 1.0)
 *   - serde_json (>= 1.0)
 *
 * Usage:
 *   Routes /api/chat in src/web/mod.rs; chat/streams/models are
 *   session-auth, model pull is admin-only. See docs/guides/chat.md and
 *   docs/guides/rag.md (grounding).
 * =============================================================================
 */

//! AI-assistant endpoints (Ollama proxy): blocking and SSE-streamed chat,
//! model list, admin-only model pull, language-aware + RAG-enriched prompts.

use crate::handlers::AppState;
use crate::utils::process::run_timed;
use crate::utils::ResponseHelper;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::{extract::State, Json};
use once_cell::sync::Lazy;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

// ── Chat (send message) ─────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct ChatRequest {
    pub message: String,
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub history: Vec<ChatMessage>,
    #[serde(default)]
    pub language: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Serialize)]
pub struct ChatResponse {
    pub success: bool,
    pub data: Option<ChatResponseData>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ChatResponseData {
    pub reply: String,
    pub conversation_id: String,
    pub model: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct OllamaChatRequest {
    model: String,
    messages: Vec<OllamaMessage>,
    stream: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct OllamaMessage {
    role: String,
    content: String,
}

#[derive(Debug, Deserialize)]
struct OllamaChatResponse {
    message: OllamaMessage,
    model: String,
    done: bool,
}

/// Base URL of the Ollama daemon; see [`crate::rag::ollama_base`] for the
/// `HOMEVAULT_OLLAMA_URL` test seam (unset in production).
fn ollama_base() -> String {
    crate::rag::ollama_base()
}

const DEFAULT_MODEL: &str = "gemma3:1b";

pub static AI_MODEL: Lazy<RwLock<String>> = Lazy::new(|| RwLock::new(DEFAULT_MODEL.to_string()));

/// Resets the active model back to the factory default — used by "Reset to
/// Defaults" on the Settings page, which otherwise never touched AI_MODEL.
pub fn reset_ai_model() {
    *AI_MODEL.write() = DEFAULT_MODEL.to_string();
}

/// Builds the system prompt in the user's selected UI language so the
/// assistant's replies match the rest of the interface instead of always
/// answering in French regardless of the `language` setting.
///
/// The feature list is deliberately the **shipped** app catalog (the ids in
/// `Desktop.svelte`'s `apps`), not an aspirational one: it used to advertise
/// "Media: video streaming with HLS, transcoding", which HomeVault does not
/// have. A model that is told a screen exists describes it — the 2026-11-29
/// live pass got an invented SMB-share procedure (an IP-address field, chmod,
/// a `proxy.ini`) out of exactly that. The last paragraph steers the model to
/// the retrieved context and forbids inventing UI detail.
fn system_prompt(language: &str) -> String {
    match language {
        "fr" => r#"Tu es un assistant IA intégré à HomeVault, un logiciel de gestion de serveur domestique.

Tu aides l'utilisateur à utiliser HomeVault. Voici les applications réellement livrées :
- Dashboard : vue d'ensemble du système (CPU, RAM, température, réseau)
- Explorateur : navigation, recherche, envoi, téléchargement, aperçu, étiquettes
- Stockage, RAID, USB Copy : disques, volumes, pools, copies automatiques
- Docker : conteneurs, images, réseaux, Compose
- Sauvegardes (Restic), Destination de sauvegarde (recevoir les sauvegardes d'un autre ordinateur), Réplication
- Instantanés (snapshots) et restauration
- Utilisateurs, Groupes, Quotas
- Partages : SMB, SFTP, FTP, WebDAV, liens de partage et demandes de fichiers
- Cloud Sync (Rclone), Syncthing
- Réseau, VPN (WireGuard / OpenVPN), Contrôle de trafic, iSCSI, DNS local
- Tâches planifiées, Journaux, Métriques, Santé
- Machines virtuelles, Terminal (admin seulement)
- Téléchargeur (aria2), Secours (récupération de données), Widgets, Paramètres

Réponds en français, de façon concise et utile.
Appuie-toi uniquement sur le contexte fourni ci-dessous quand il existe : cite les
noms de boutons, de champs et de sections exactement tels qu'ils y figurent.
N'invente jamais un écran, un champ, une adresse IP, un port ou une étape qui n'y
est pas — si le contexte ne décrit pas l'action demandée, dis-le et indique
l'application concernée. Ne répète pas le contexte : réponds à la question."#.to_string(),
        "de" => r#"Du bist ein in HomeVault integrierter KI-Assistent, eine Software zur Verwaltung von Heimservern.

Du hilfst dem Benutzer bei der Nutzung von HomeVault. Dies sind die tatsächlich vorhandenen Anwendungen:
- Dashboard: Systemübersicht (CPU, RAM, Temperatur, Netzwerk)
- Datei-Explorer: Navigation, Suche, Upload, Download, Vorschau, Tags
- Speicher, RAID, USB Copy: Datenträger, Volumes, Pools, automatische Kopien
- Docker: Container, Images, Netzwerke, Compose
- Backups (Restic), Backup-Ziel (Backups eines anderen Rechners empfangen), Replikation
- Snapshots und Wiederherstellung
- Benutzer, Gruppen, Kontingente
- Freigaben: SMB, SFTP, FTP, WebDAV, Freigabelinks und Dateianfragen
- Cloud Sync (Rclone), Syncthing
- Netzwerk, VPN (WireGuard / OpenVPN), Traffic-Kontrolle, iSCSI, lokales DNS
- Geplante Aufgaben, Journal, Metriken, Health
- Virtuelle Maschinen, Terminal (nur Administratoren)
- Downloader (aria2), Rescue (Datenrettung), Widgets, Einstellungen

Antworte auf Deutsch, prägnant und hilfreich.
Stütze dich ausschließlich auf den unten mitgelieferten Kontext, wenn er vorhanden
ist: nenne Knöpfe, Felder und Abschnitte genau so, wie sie dort stehen. Erfinde
niemals einen Bildschirm, ein Feld, eine IP-Adresse, einen Port oder einen
Schritt, der dort nicht steht — beschreibt der Kontext die gewünschte Aktion
nicht, sage das und nenne die zuständige Anwendung. Wiederhole den Kontext nicht:
antworte auf die Frage."#.to_string(),
        "es" => r#"Eres un asistente de IA integrado en HomeVault, un software de gestión de servidores domésticos.

Ayudas al usuario a utilizar HomeVault. Estas son las aplicaciones realmente incluidas:
- Dashboard: vista general del sistema (CPU, RAM, temperatura, red)
- Explorador: navegación, búsqueda, subida, descarga, vista previa, etiquetas
- Almacenamiento, RAID, USB Copy: discos, volúmenes, pools, copias automáticas
- Docker: contenedores, imágenes, redes, Compose
- Copias de seguridad (Restic), Destino de copias (recibir copias de otro equipo), Replicación
- Instantáneas (snapshots) y restauración
- Usuarios, Grupos, Cuotas
- Recursos compartidos: SMB, SFTP, FTP, WebDAV, enlaces de compartición y solicitudes de archivos
- Cloud Sync (Rclone), Syncthing
- Red, VPN (WireGuard / OpenVPN), Control de tráfico, iSCSI, DNS local
- Tareas programadas, Registro, Métricas, Salud
- Máquinas virtuales, Terminal (solo administradores)
- Descargador (aria2), Rescate (recuperación de datos), Widgets, Ajustes

Responde en español de forma concisa y útil.
Apóyate únicamente en el contexto que se incluye abajo cuando exista: nombra los
botones, campos y secciones exactamente como aparecen allí. No inventes nunca una
pantalla, un campo, una dirección IP, un puerto ni un paso que no esté allí — si el
contexto no describe la acción pedida, dilo e indica la aplicación correspondiente.
No repitas el contexto: responde a la pregunta."#.to_string(),
        _ => r#"You are an AI assistant integrated into HomeVault, home server management software.

You help the user operate HomeVault. These are the applications it actually ships:
- Dashboard: system overview (CPU, RAM, temperature, network)
- File Explorer: navigation, search, upload, download, preview, tags
- Storage, RAID, USB Copy: disks, volumes, pools, one-touch copies
- Docker: containers, images, networks, Compose
- Backups (Restic), Backup destination (receive another computer's backups), Replication
- Snapshots and rollback
- Users, Groups, Quotas
- Shares: SMB, SFTP, FTP, WebDAV, share links and file requests
- Cloud Sync (Rclone), Syncthing
- Network, VPN (WireGuard / OpenVPN), Traffic control, iSCSI, local DNS
- Scheduled Tasks, System Journal, Metrics, Health
- Virtual Machines, Terminal (admins only)
- Downloader (aria2), Rescue (data recovery), Widgets, Settings

Reply in English, concisely and helpfully.
Lean **only** on the context supplied below when it exists: name the buttons,
fields and sections exactly as they appear there. Never invent a screen, a field,
an IP address, a port or a step that is not in it — if the context does not
describe the requested action, say so and name the application that owns it.
Do not repeat the context back: answer the question."#.to_string(),
    }
}

/// Translates the "no/invalid session" chat error into the user's selected
/// UI language, matching `system_prompt`'s own per-language handling instead
/// of always reporting the message in French regardless of `language`.
fn session_error_message(language: &str) -> &'static str {
    match language {
        "fr" => "Session invalide ou manquante",
        "de" => "Ungültige oder fehlende Sitzung",
        "es" => "Sesión inválida o ausente",
        _ => "Invalid or missing session",
    }
}

/// Enrich the system prompt with RAG context from the knowledge base.
/// If no index exists or embedding fails, falls back to the plain prompt.
async fn system_prompt_with_rag(language: &str, message: &str, pool: &sqlx::SqlitePool) -> String {
    let base = system_prompt(language);

    // Try to generate query embedding and search. A RAG failure degrades to
    // the plain prompt (chat must still work), but it is logged so an empty
    // knowledge base and a broken one are tellable apart in the logs.
    let context = match crate::rag::generate_embeddings(&[message.to_string()]).await {
        Ok(embeddings) => {
            if let Some(query_emb) = embeddings.first() {
                match crate::rag::search_similar(pool, query_emb, 5).await {
                    Ok(results) => crate::rag::build_rag_context(&results),
                    Err(e) => {
                        tracing::warn!("RAG search failed, answering without context: {}", e);
                        String::new()
                    }
                }
            } else {
                String::new()
            }
        }
        Err(e) => {
            tracing::warn!(
                "RAG query embedding failed, answering without context: {}",
                e
            );
            String::new()
        }
    };

    if context.is_empty() {
        base
    } else {
        format!("{}\n{}", base, context)
    }
}

pub async fn handle_chat_send(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<ChatRequest>,
) -> Json<ChatResponse> {
    let language = req.language.as_deref().unwrap_or("en");

    // The envelope is always `200` (the desktop reads `success`), but the
    // decision is the shared guard's (ROADMAP X.7/X.8).
    if crate::handlers::admin_guard::require_auth(&state, &headers)
        .await
        .is_err()
    {
        return Json(ChatResponse {
            success: false,
            data: None,
            error: Some(session_error_message(language).to_string()),
        });
    }

    let model = AI_MODEL.read().clone();
    let conv_id = req
        .conversation_id
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    let mut ollama_messages: Vec<OllamaMessage> = Vec::new();

    ollama_messages.push(OllamaMessage {
        role: "system".to_string(),
        content: system_prompt_with_rag(language, &req.message, &state.db.pool()).await,
    });

    for msg in &req.history {
        ollama_messages.push(OllamaMessage {
            role: msg.role.clone(),
            content: msg.content.clone(),
        });
    }

    ollama_messages.push(OllamaMessage {
        role: "user".to_string(),
        content: req.message.clone(),
    });

    let ollama_req = OllamaChatRequest {
        model: model.clone(),
        messages: ollama_messages,
        stream: false,
    };

    match send_to_ollama(&ollama_req).await {
        Ok(response) => Json(ChatResponse {
            success: true,
            data: Some(ChatResponseData {
                reply: response.message.content,
                conversation_id: conv_id,
                model: response.model,
            }),
            error: None,
        }),
        Err(e) => Json(ChatResponse {
            success: false,
            data: None,
            error: Some(format!("AI communication error: {}", e)),
        }),
    }
}

async fn send_to_ollama(req: &OllamaChatRequest) -> Result<OllamaChatResponse, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .map_err(|e| e.to_string())?;

    let response = client
        .post(format!("{}/api/chat", ollama_base()))
        .json(req)
        .send()
        .await
        .map_err(|e| format!("{}", e))?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(format!("Ollama responded with status {}: {}", status, body));
    }

    response
        .json::<OllamaChatResponse>()
        .await
        .map_err(|e| format!("Failed to parse the Ollama response: {}", e))
}

/// Streaming counterpart of `handle_chat_send`: proxies Ollama's
/// newline-delimited-JSON `/api/chat` stream out as SSE `chunk` events (one
/// per incremental token/word) followed by a final `done` event, so the
/// frontend can render the reply as it's generated instead of waiting for
/// the whole thing — a 7B model on CPU can otherwise take 10-30s of silence.
pub async fn handle_chat_send_stream(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<ChatRequest>,
) -> Response {
    use axum::response::sse::{Event, Sse};
    use axum::response::IntoResponse;
    use futures_util::StreamExt;
    use std::convert::Infallible;

    let language = req.language.clone().unwrap_or_else(|| "en".to_string());

    if crate::handlers::admin_guard::require_auth(&state, &headers)
        .await
        .is_err()
    {
        return ResponseHelper::json_unauthorized(session_error_message(&language).to_string());
    }

    let model = AI_MODEL.read().clone();
    let conv_id = req
        .conversation_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    let mut ollama_messages: Vec<OllamaMessage> = Vec::new();
    ollama_messages.push(OllamaMessage {
        role: "system".to_string(),
        content: system_prompt_with_rag(&language, &req.message, &state.db.pool()).await,
    });
    for msg in &req.history {
        ollama_messages.push(OllamaMessage {
            role: msg.role.clone(),
            content: msg.content.clone(),
        });
    }
    ollama_messages.push(OllamaMessage {
        role: "user".to_string(),
        content: req.message.clone(),
    });

    let ollama_req = OllamaChatRequest {
        model,
        messages: ollama_messages,
        stream: true,
    };

    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(180))
        .build()
    {
        Ok(c) => c,
        Err(e) => return ResponseHelper::json_error(format!("HTTP client error: {}", e)),
    };

    let ollama_resp = match client
        .post(format!("{}/api/chat", ollama_base()))
        .json(&ollama_req)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => resp,
        Ok(resp) => {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return ResponseHelper::json_error(format!(
                "Ollama responded with status {}: {}",
                status, body
            ));
        }
        Err(e) => return ResponseHelper::json_error(format!("Cannot reach Ollama: {}", e)),
    };

    let stream = async_stream::stream! {
        let mut byte_stream = ollama_resp.bytes_stream();
        let mut buffer = String::new();

        loop {
            let chunk = match byte_stream.next().await {
                Some(Ok(bytes)) => bytes,
                Some(Err(e)) => {
                    yield Ok::<Event, Infallible>(Event::default().event("error").data(e.to_string()));
                    return;
                }
                None => break,
            };
            buffer.push_str(&String::from_utf8_lossy(&chunk));

            // Ollama streams one JSON object per line (NDJSON), not real SSE.
            while let Some(pos) = buffer.find('\n') {
                let line = buffer[..pos].trim().to_string();
                buffer.drain(..=pos);
                if line.is_empty() {
                    continue;
                }

                let parsed: OllamaChatResponse = match serde_json::from_str(&line) {
                    Ok(p) => p,
                    Err(_) => continue,
                };

                if !parsed.message.content.is_empty() {
                    let payload = serde_json::json!({ "content": parsed.message.content }).to_string();
                    yield Ok(Event::default().event("chunk").data(payload));
                }

                if parsed.done {
                    let payload = serde_json::json!({
                        "conversation_id": conv_id,
                        "model": parsed.model,
                    }).to_string();
                    yield Ok(Event::default().event("done").data(payload));
                    return;
                }
            }
        }
    };

    Sse::new(stream).into_response()
}

// ── Model management ────────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize)]
pub struct OllamaModel {
    pub name: String,
    #[serde(default)]
    pub modified_at: String,
    #[serde(default)]
    pub size: u64,
    /// Ollama's own capability list, e.g. `["completion"]` for a chat model
    /// or `["embedding"]` for `nomic-embed-text`. Older daemons omit it.
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// Whether a model can hold a chat conversation.
///
/// `nomic-embed-text` (the knowledge base's embedding model) is served by the
/// same daemon and therefore appears in `/api/tags`, but Ollama answers
/// `400 "… does not support chat"` for it. Offering it as a chat model gave
/// the operator a select whose every choice failed. An empty capability list
/// means an older Ollama that does not report them, so it fails **open** — the
/// model stays selectable rather than disappearing from a working install.
pub fn supports_chat(model: &OllamaModel) -> bool {
    model.capabilities.is_empty() || model.capabilities.iter().any(|c| c == "completion")
}

#[derive(Debug, Deserialize)]
struct OllamaTagsResponse {
    models: Vec<OllamaModel>,
}

#[derive(Debug, Serialize)]
pub struct ModelsListResponse {
    pub success: bool,
    pub data: Option<ModelsListData>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ModelsListData {
    pub models: Vec<OllamaModel>,
    pub current: String,
    pub ollama_running: bool,
}

pub async fn handle_chat_models_list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Json<ModelsListResponse> {
    if crate::handlers::admin_guard::require_auth(&state, &headers)
        .await
        .is_err()
    {
        return Json(ModelsListResponse {
            success: false,
            data: None,
            error: Some("Invalid or missing session".to_string()),
        });
    }

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string());

    let client = match client {
        Ok(c) => c,
        Err(e) => {
            return Json(ModelsListResponse {
                success: false,
                data: Some(ModelsListData {
                    models: vec![],
                    current: AI_MODEL.read().clone(),
                    ollama_running: false,
                }),
                error: Some(e),
            })
        }
    };

    let response = client
        .get(format!("{}/api/tags", ollama_base()))
        .send()
        .await;

    match response {
        Ok(resp) if resp.status().is_success() => match resp.json::<OllamaTagsResponse>().await {
            Ok(tags) => Json(ModelsListResponse {
                success: true,
                data: Some(ModelsListData {
                    // Every installed model, embedding models included: the
                    // Knowledge Base card matches the embedding model against
                    // this list. `capabilities` travels with each entry so a
                    // caller that offers a chat model (Settings → AI) can skip
                    // the ones Ollama refuses with `400 … does not support
                    // chat`.
                    models: tags.models,
                    current: AI_MODEL.read().clone(),
                    ollama_running: true,
                }),
                error: None,
            }),
            Err(e) => Json(ModelsListResponse {
                success: false,
                data: Some(ModelsListData {
                    models: vec![],
                    current: AI_MODEL.read().clone(),
                    ollama_running: true,
                }),
                error: Some(format!("Failed to parse the Ollama response: {}", e)),
            }),
        },
        Ok(_) => Json(ModelsListResponse {
            success: false,
            data: Some(ModelsListData {
                models: vec![],
                current: AI_MODEL.read().clone(),
                ollama_running: false,
            }),
            error: Some("Ollama is not responding".to_string()),
        }),
        Err(e) => Json(ModelsListResponse {
            success: false,
            data: Some(ModelsListData {
                models: vec![],
                current: AI_MODEL.read().clone(),
                ollama_running: false,
            }),
            error: Some(format!("Cannot reach Ollama: {}", e)),
        }),
    }
}

#[derive(Debug, Deserialize)]
pub struct PullModelRequest {
    pub name: String,
}

#[derive(Debug, Serialize)]
pub struct PullModelResponse {
    pub success: bool,
    pub message: Option<String>,
    pub error: Option<String>,
}

/// One NDJSON line of Ollama's `POST /api/pull` stream.
#[derive(Deserialize)]
struct OllamaPullLine {
    status: Option<String>,
    total: Option<u64>,
    completed: Option<u64>,
    error: Option<String>,
}

pub async fn handle_chat_models_pull(
    State(_state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<PullModelRequest>,
) -> Response {
    use futures_util::StreamExt;

    // Admin-only: `403` for a signed-in non-admin, `401` for no session.
    if let Err(resp) = crate::handlers::admin_guard::require_admin(&_state, &headers).await {
        return resp;
    }

    let model_name = req.name.trim().to_string();
    if model_name.is_empty() {
        return ResponseHelper::json_error("Model name is required".to_string());
    }

    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(600))
        .build()
    {
        Ok(c) => c,
        Err(e) => return ResponseHelper::json_error(format!("HTTP client error: {}", e)),
    };

    // Register a progress job so the download shows in the desktop activity
    // taskbar with a real percentage (multi-GB models). We stream Ollama's
    // NDJSON progress but still answer the request synchronously, once done,
    // with the same `{success, message}` envelope the frontend expects.
    let job = crate::sse::PROGRESS_MANAGER.create_job(
        crate::sse::JobType::Custom("ollama_pull".to_string()),
        &format!("Downloading {}", model_name),
    );

    let pull_body = serde_json::json!({
        "name": model_name,
        "stream": true,
    });

    let response = client
        .post(format!("{}/api/pull", ollama_base()))
        .json(&pull_body)
        .send()
        .await;

    let resp = match response {
        Ok(resp) if resp.status().is_success() => resp,
        Ok(resp) => {
            let body = resp.text().await.unwrap_or_default();
            crate::sse::PROGRESS_MANAGER.fail_job(&job, &body);
            return ResponseHelper::json_error(format!("Model installation failed: {}", body));
        }
        Err(e) => {
            crate::sse::PROGRESS_MANAGER.fail_job(&job, &e.to_string());
            return ResponseHelper::json_error(format!("Could not reach Ollama: {}", e));
        }
    };

    let mut byte_stream = resp.bytes_stream();
    let mut buffer = String::new();
    let mut stream_error: Option<String> = None;

    'outer: while let Some(chunk) = byte_stream.next().await {
        let bytes = match chunk {
            Ok(b) => b,
            Err(e) => {
                stream_error = Some(e.to_string());
                break;
            }
        };
        buffer.push_str(&String::from_utf8_lossy(&bytes));
        while let Some(pos) = buffer.find('\n') {
            let line = buffer[..pos].trim().to_string();
            buffer.drain(..=pos);
            if line.is_empty() {
                continue;
            }
            let Ok(p) = serde_json::from_str::<OllamaPullLine>(&line) else {
                continue;
            };
            if let Some(err) = p.error {
                stream_error = Some(err);
                break 'outer;
            }
            // Only emit a percentage for the layer-download lines; the
            // "pulling manifest" / "verifying" phases stay indeterminate.
            if let (Some(done), Some(total)) = (p.completed, p.total) {
                if total > 0 {
                    let pct = (done as f64 / total as f64) * 100.0;
                    crate::sse::PROGRESS_MANAGER.emit_progress(
                        &job,
                        pct,
                        p.status.as_deref().unwrap_or("downloading"),
                    );
                }
            }
        }
    }

    if let Some(err) = stream_error {
        crate::sse::PROGRESS_MANAGER.fail_job(&job, &err);
        return ResponseHelper::json_error(format!("Model installation failed: {}", err));
    }

    crate::sse::PROGRESS_MANAGER.complete_job(&job, &format!("{} installed", model_name));
    ResponseHelper::json_success(serde_json::json!({
        "success": true,
        "message": format!("Model '{}' installed successfully", model_name),
    }))
}

#[derive(Debug, Serialize)]
pub struct ModelGetData {
    pub model: String,
}

pub async fn handle_chat_model_get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = crate::handlers::admin_guard::require_auth(&state, &headers).await {
        return resp;
    }

    let model = AI_MODEL.read().clone();
    ResponseHelper::json_success(ModelGetData { model })
}

#[derive(Debug, Deserialize)]
pub struct ModelSetRequest {
    pub model: String,
}

#[derive(Debug, Serialize)]
pub struct ModelSetResponse {
    pub success: bool,
    pub message: Option<String>,
    pub error: Option<String>,
}

pub async fn handle_chat_model_set(
    State(_state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<ModelSetRequest>,
) -> Response {
    // Admin-only: `403` for a signed-in non-admin, `401` for no session.
    if let Err(resp) = crate::handlers::admin_guard::require_admin(&_state, &headers).await {
        return resp;
    }

    let model_name = req.model.trim().to_string();
    if model_name.is_empty() {
        return ResponseHelper::json_error(crate::i18n::t("chat.model_name_required"));
    }

    // Refuse a model that Ollama itself says cannot chat. The knowledge base's
    // embedding model (`nomic-embed-text`) is served by the same daemon and was
    // therefore settable as the assistant's model; every message then failed
    // with `400 … does not support chat`. Only an *installed* model can be
    // classified — an unreachable daemon or an unknown name is accepted, so
    // saving a choice while Ollama is down still works.
    if let Some(reason) = chat_model_refusal(&model_name).await {
        return ResponseHelper::json_error(reason);
    }

    {
        let mut current = AI_MODEL.write();
        *current = model_name.clone();
    }

    crate::settings_persistence::save_ai_model(&model_name);

    ResponseHelper::json_success(serde_json::json!({
        "success": true,
        "message": crate::i18n::t_var("chat.model_changed", "model", &model_name),
    }))
}

/// Returns why `model_name` cannot be the assistant's model, or `None`.
///
/// `Some` only for a model that is installed **and** reports capabilities that
/// exclude `completion`. Everything else is `None`: an unknown name is left to
/// fail visibly at the next message, and an unreachable daemon must not block
/// saving a preference.
async fn chat_model_refusal(model_name: &str) -> Option<String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .ok()?;
    let resp = client
        .get(format!("{}/api/tags", ollama_base()))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let tags = resp.json::<OllamaTagsResponse>().await.ok()?;
    let model = tags.models.into_iter().find(|m| m.name == model_name)?;
    if supports_chat(&model) {
        return None;
    }
    Some(format!(
        "'{}' cannot be used as the chat model (it only supports: {}). Pick a chat model in Settings > AI Assistant.",
        model_name,
        model.capabilities.join(", ")
    ))
}

// ── Model recommendations ──────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct RecommendResponse {
    pub success: bool,
    pub data: RecommendData,
}

#[derive(Debug, Serialize)]
pub struct RecommendData {
    pub recommendations: Vec<ModelRecommendation>,
    pub system: SystemSpecs,
}

#[derive(Debug, Serialize)]
pub struct ModelRecommendation {
    pub name: &'static str,
    pub description: &'static str,
    pub min_ram_gb: u64,
    pub min_vram_gb: Option<u64>,
    pub requires_gpu: bool,
    pub speed: &'static str,
    pub size_gb: f64,
    /// False when the model needs more memory than this host has: still
    /// listed (the operator may plan a RAM upgrade), never the top pick.
    pub fits: bool,
}

/// How many models the Settings card proposes. Five gives the operator a
/// real choice — the smallest thing that fits this host, a middle step, and
/// the best it can actually run — without turning the card into a catalog.
const RECOMMENDATION_COUNT: usize = 5;

/// Ranking tier of a model on one host: does it fit at all, and how
/// comfortably.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Fit {
    /// Needs more memory than the host has — never proposed.
    TooBig,
    /// Fits in RAM only: usable, CPU inference, slow on a small board.
    CpuOnly,
    /// Fits in GPU VRAM: the preferred case.
    Gpu,
}

#[derive(Debug, Serialize)]
pub struct SystemSpecs {
    pub total_ram_gb: u64,
    pub has_gpu: bool,
    pub gpu_name: Option<String>,
    pub gpu_vram_gb: Option<u64>,
}

/// Every entry exists in the public Ollama library (a name that does not
/// resolve would fail at `ollama pull`, which is the one failure mode this
/// catalog must never ship). Sizes are the published Q4 quantisation, RAM
/// floors are size + ~40 % for the KV cache and the runtime.
const MODEL_CATALOG: &[ModelRecommendation] = &[
    ModelRecommendation {
        name: "qwen3:0.6b",
        description:
            "Le plus petit modèle utile. Pour un Raspberry Pi ou une machine à 1 Go de RAM.",
        min_ram_gb: 1,
        min_vram_gb: None,
        requires_gpu: false,
        speed: "instantané",
        size_gb: 0.4,
        fits: true,
    },
    ModelRecommendation {
        name: "gemma3:1b",
        description:
            "Ultra-léger et multilingue (dont le français). Le bon défaut d'une petite configuration.",
        min_ram_gb: 2,
        min_vram_gb: Some(1),
        requires_gpu: false,
        speed: "très rapide",
        size_gb: 0.8,
        fits: true,
    },
    ModelRecommendation {
        name: "deepseek-r1:1.5b",
        description:
            "Petit modèle de raisonnement : justifie ses réponses étape par étape, utile pour diagnostiquer un incident.",
        min_ram_gb: 2,
        min_vram_gb: Some(1),
        requires_gpu: false,
        speed: "rapide",
        size_gb: 1.1,
        fits: true,
    },
    ModelRecommendation {
        name: "llama3.2:1b",
        description:
            "Généraliste léger et très bien outillé. À l'aise en anglais et sur le code.",
        min_ram_gb: 2,
        min_vram_gb: Some(1),
        requires_gpu: false,
        speed: "très rapide",
        size_gb: 1.3,
        fits: true,
    },
    ModelRecommendation {
        name: "qwen3:1.7b",
        description:
            "Meilleur compromis taille/qualité sous 4 Go de RAM. Bon suivi d'instructions.",
        min_ram_gb: 3,
        min_vram_gb: Some(2),
        requires_gpu: false,
        speed: "rapide",
        size_gb: 1.4,
        fits: true,
    },
    ModelRecommendation {
        name: "llama3.2:3b",
        description:
            "Solide généraliste pour un serveur de 4 Go. Bon en résumé et en explication de commandes.",
        min_ram_gb: 4,
        min_vram_gb: Some(2),
        requires_gpu: false,
        speed: "rapide",
        size_gb: 2.0,
        fits: true,
    },
    ModelRecommendation {
        name: "phi4-mini",
        description:
            "Petit modèle orienté raisonnement et mathématiques, très précis pour sa taille.",
        min_ram_gb: 5,
        min_vram_gb: Some(3),
        requires_gpu: false,
        speed: "moyen",
        size_gb: 2.5,
        fits: true,
    },
    ModelRecommendation {
        name: "qwen3:4b",
        description:
            "Excellent rapport qualité/ressources, multilingue. Le choix par défaut d'un serveur de 6 Go.",
        min_ram_gb: 5,
        min_vram_gb: Some(3),
        requires_gpu: false,
        speed: "moyen",
        size_gb: 2.6,
        fits: true,
    },
    ModelRecommendation {
        name: "gemma3:4b",
        description:
            "Très bon en français et en rédaction. Demande 6 Go de RAM et de la patience sur un CPU.",
        min_ram_gb: 6,
        min_vram_gb: Some(4),
        requires_gpu: false,
        speed: "moyen",
        size_gb: 3.3,
        fits: true,
    },
    ModelRecommendation {
        name: "mistral:7b",
        description:
            "Vétéran fiable et concis. Confortable à partir de 10 Go de RAM, ou sur un GPU 6 Go.",
        min_ram_gb: 10,
        min_vram_gb: Some(6),
        requires_gpu: false,
        speed: "lent (CPU) / rapide (GPU)",
        size_gb: 4.4,
        fits: true,
    },
    ModelRecommendation {
        name: "llama3.1:8b",
        description:
            "Généraliste haut de gamme : le meilleur raisonnement accessible sur un serveur de 12 Go.",
        min_ram_gb: 12,
        min_vram_gb: Some(6),
        requires_gpu: false,
        speed: "lent (CPU) / rapide (GPU)",
        size_gb: 4.9,
        fits: true,
    },
    ModelRecommendation {
        name: "qwen3:8b",
        description:
            "Le plus capable de la sélection. Pour un serveur de 12 Go ou un GPU 8 Go.",
        min_ram_gb: 12,
        min_vram_gb: Some(8),
        requires_gpu: false,
        speed: "lent (CPU) / rapide (GPU)",
        size_gb: 5.2,
        fits: true,
    },
];

fn detect_system_specs() -> SystemSpecs {
    let total_ram_kb = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|content| {
            content.lines().find_map(|line| {
                if line.starts_with("MemTotal:") {
                    line.split_whitespace()
                        .nth(1)
                        .and_then(|v| v.parse::<u64>().ok())
                } else {
                    None
                }
            })
        })
        .unwrap_or(0);

    let total_ram_gb = total_ram_kb / (1024 * 1024);

    let (gpu_name, gpu_vram_bytes) = detect_gpu();

    let has_gpu = gpu_name.is_some();
    let gpu_vram_gb = gpu_vram_bytes.map(|b| b / (1024 * 1024 * 1024));

    SystemSpecs {
        total_ram_gb,
        has_gpu,
        gpu_name,
        gpu_vram_gb,
    }
}

fn detect_gpu() -> (Option<String>, Option<u64>) {
    // GPU probes are the classic "hangs for ever" case: `nvidia-smi` on a
    // wedged driver, or `rocm-smi` on a GPU in a bad power state, can block
    // indefinitely. Both are bounded (ROADMAP X.9).
    const GPU_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

    if let Ok(output) = run_timed(
        std::process::Command::new("nvidia-smi").args([
            "--query-gpu=name,memory.total",
            "--format=csv,noheader,nounits",
        ]),
        GPU_PROBE_TIMEOUT,
    ) {
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            if let Some(first_line) = stdout.lines().next() {
                let parts: Vec<&str> = first_line.split(',').map(|s| s.trim()).collect();
                let name = parts.first().map(|s| s.to_string());
                let vram_mib = parts.get(1).and_then(|s| s.parse::<u64>().ok());
                let vram_bytes = vram_mib.map(|m| m * 1024 * 1024);
                return (name, vram_bytes);
            }
        }
    }

    if let Ok(output) = run_timed(
        std::process::Command::new("rocm-smi").args(["--showmeminfo", "vram"]),
        GPU_PROBE_TIMEOUT,
    ) {
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            for line in stdout.lines() {
                if line.contains("VRAM Total Memory") {
                    if let Some(val) = line
                        .split(':')
                        .next_back()
                        .and_then(|s| s.trim().parse::<u64>().ok())
                    {
                        return (Some("AMD GPU".to_string()), Some(val));
                    }
                }
            }
        }
    }

    (None, None)
}

/// How well one catalog entry fits this host. Pure, so the whole ranking is
/// testable without touching `/proc` or a GPU.
///
/// A model is proposed first when its memory floor is met — telling an
/// operator to pull a 5 GB model on a 2 GB board is not a recommendation, it
/// is a failed download. GPU fit ranks above CPU fit because Ollama keeps the
/// whole model in VRAM when it can, which is the difference between "answers
/// in seconds" and "answers in minutes" on an appliance.
fn fit_for(model: &ModelRecommendation, specs: &SystemSpecs) -> Fit {
    let ram_ok = specs.total_ram_gb >= model.min_ram_gb;
    let vram_ok = specs.has_gpu
        && model
            .min_vram_gb
            .map(|need| specs.gpu_vram_gb.unwrap_or(0) >= need)
            .unwrap_or(false);

    if vram_ok {
        Fit::Gpu
    } else if ram_ok {
        Fit::CpuOnly
    } else {
        Fit::TooBig
    }
}

/// Ranks `MODEL_CATALOG` for a given host and returns
/// [`RECOMMENDATION_COUNT`] models, best fit first. Pure — separated out so it
/// can be unit-tested without an `AppState`, and so the handler stays a thin
/// auth + `detect_system_specs` + this call.
///
/// The order is a ladder the operator can read: what this host runs best
/// (GPU-fit first, then the largest model that fits in RAM), then progressively
/// smaller and faster choices. When fewer than five fit, the list is completed
/// with the next smallest models that do not, flagged `fits: false` — the
/// operator sees the upgrade path instead of an empty half-card, and the UI
/// never labels one of those "best choice".
fn recommend_models(specs: &SystemSpecs) -> Vec<ModelRecommendation> {
    let mut ranked: Vec<(Fit, &ModelRecommendation)> = MODEL_CATALOG
        .iter()
        .map(|m| (fit_for(m, specs), m))
        .collect();

    ranked.sort_by(|a, b| {
        // Models that fit come first.
        let a_fits = a.0 != Fit::TooBig;
        let b_fits = b.0 != Fit::TooBig;
        b_fits
            .cmp(&a_fits)
            // Among fitting models: GPU fit, then the most capable (largest).
            .then(b.0.cmp(&a.0))
            // Among models that do not fit: the closest to usable first.
            .then_with(|| {
                if a_fits {
                    b.1.min_ram_gb.cmp(&a.1.min_ram_gb)
                } else {
                    a.1.min_ram_gb.cmp(&b.1.min_ram_gb)
                }
            })
            .then(a.1.name.cmp(b.1.name))
    });

    ranked
        .into_iter()
        .take(RECOMMENDATION_COUNT)
        .map(|(fit, m)| ModelRecommendation {
            name: m.name,
            description: m.description,
            min_ram_gb: m.min_ram_gb,
            min_vram_gb: m.min_vram_gb,
            requires_gpu: m.requires_gpu,
            speed: m.speed,
            size_gb: m.size_gb,
            fits: fit != Fit::TooBig,
        })
        .collect()
}

/// Returns model recommendations for this host. Requires a valid session —
/// like every other chat endpoint (2026-07-13 audit). Without the check an
/// unauthenticated caller could read the host's RAM + GPU via this handler.
pub async fn handle_chat_models_recommend(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = crate::handlers::admin_guard::require_auth(&state, &headers).await {
        return resp;
    }

    // `detect_system_specs` reads /proc and shells out to `nvidia-smi` /
    // `rocm-smi`; both block, so they run on the blocking pool rather than on
    // the async runtime (same shape as the MCP docker call).
    let specs = tokio::task::spawn_blocking(detect_system_specs)
        .await
        .unwrap_or_else(|e| {
            tracing::warn!("system spec probe failed: {}", e);
            SystemSpecs {
                total_ram_gb: 0,
                has_gpu: false,
                gpu_name: None,
                gpu_vram_gb: None,
            }
        });
    let recommendations = recommend_models(&specs);

    Json(RecommendResponse {
        success: true,
        data: RecommendData {
            recommendations,
            system: specs,
        },
    })
    .into_response()
}

#[cfg(test)]
mod tests {
    //! Pure logic/unit tests for the AI Assistant (Chat) handler module.
    //!
    //! Covers the deterministic pieces: the per-language `system_prompt` and
    //! `session_error_message` (the fix for "always answered in French"),
    //! `reset_ai_model`, the `MODEL_CATALOG` invariants + the recommendation
    //! scorer, and the serde mapping of Ollama's REST responses.
    //!
    //! No HTTP, no Ollama process. `AI_MODEL` is a process-global, so tests
    //! that touch it serialise behind a mutex and restore it.
    //!
    //! Run: `cargo test handlers::chat::tests`

    use super::*;
    use std::sync::Mutex;

    static MODEL_LOCK: Mutex<()> = Mutex::new(());

    // -- system_prompt --------------------------------------------------

    #[test]
    fn test_system_prompt_is_localised() {
        assert!(system_prompt("fr").contains("Réponds en français"));
        assert!(system_prompt("de").contains("Antworte auf Deutsch"));
        assert!(system_prompt("es").contains("Responde en español"));
        assert!(system_prompt("en").contains("Reply in English"));
    }

    #[test]
    fn test_system_prompt_unknown_language_falls_back_to_english() {
        assert_eq!(system_prompt("pt"), system_prompt("en"));
        assert_eq!(system_prompt(""), system_prompt("en"));
        assert!(system_prompt("zz").contains("Reply in English"));
    }

    #[test]
    fn test_system_prompt_always_names_the_product_and_features() {
        for lang in ["fr", "de", "es", "en", "xx"] {
            let p = system_prompt(lang);
            assert!(p.contains("HomeVault"), "{lang}");
            assert!(p.to_lowercase().contains("docker"), "{lang}");
            // Guide the model onto the retrieved context instead of letting it
            // describe a screen from memory. The noun is localised
            // (contexte / Kontext / contexto / context).
            let p_lower = p.to_lowercase();
            assert!(
                ["context", "kontext", "contexte", "contexto"]
                    .iter()
                    .any(|word| p_lower.contains(word)),
                "the prompt must tell the model to use the supplied context ({lang})"
            );
        }
    }

    /// The prompt advertised a "Media: HLS streaming, transcoding" feature that
    /// HomeVault does not ship. A model told a screen exists describes it, and
    /// the 2026-11-29 live pass got an invented SMB-share procedure (an IP
    /// address field, chmod, `proxy.ini`) out of that kind of licence. The
    /// feature list is the shipped catalog, so a non-existent screen must not
    /// be named in any language.
    #[test]
    fn test_system_prompt_does_not_advertise_a_feature_that_is_not_shipped() {
        for lang in ["fr", "de", "es", "en"] {
            let p = system_prompt(lang).to_lowercase();
            assert!(
                !p.contains("hls") && !p.contains("transcod"),
                "the prompt must not advertise a Media/HLS feature HomeVault does not have ({lang})"
            );
        }
    }

    // -- session_error_message ------------------------------------

    #[test]
    fn test_session_error_message_is_localised() {
        assert_eq!(session_error_message("fr"), "Session invalide ou manquante");
        assert_eq!(
            session_error_message("de"),
            "Ungültige oder fehlende Sitzung"
        );
        assert_eq!(session_error_message("es"), "Sesión inválida o ausente");
        assert_eq!(session_error_message("en"), "Invalid or missing session");
        assert_eq!(session_error_message("ja"), "Invalid or missing session");
    }

    // -- supports_chat (embedding vs chat model) ------------------

    #[test]
    fn test_supports_chat_reads_the_capability_list() {
        let chat = OllamaModel {
            name: "gemma3:1b".into(),
            modified_at: String::new(),
            size: 0,
            capabilities: vec!["completion".into()],
        };
        assert!(supports_chat(&chat));

        // `nomic-embed-text` is served by the same daemon but answers
        // `400 … does not support chat`.
        let embed = OllamaModel {
            name: "nomic-embed-text:latest".into(),
            modified_at: String::new(),
            size: 0,
            capabilities: vec!["embedding".into()],
        };
        assert!(!supports_chat(&embed));

        // An older daemon reports no capabilities: fail open, never hide a
        // working model.
        let unknown = OllamaModel {
            name: "legacy:7b".into(),
            modified_at: String::new(),
            size: 0,
            capabilities: vec![],
        };
        assert!(supports_chat(&unknown));
    }

    /// The model list must carry `capabilities` through to the client, or the
    /// UI cannot tell the embedding model apart from a chat model.
    #[test]
    fn test_ollama_tags_response_parses_capabilities() {
        let raw = r#"{"models":[
            {"name":"gemma3:1b","modified_at":"","size":1,"capabilities":["completion"]},
            {"name":"nomic-embed-text:latest","modified_at":"","size":2,"capabilities":["embedding"]}
        ]}"#;
        let parsed: OllamaTagsResponse = serde_json::from_str(raw).expect("parse");
        assert_eq!(
            parsed.models[0].capabilities,
            vec!["completion".to_string()]
        );
        assert!(!supports_chat(&parsed.models[1]));
    }

    // -- reset_ai_model -----------------------------------------

    #[test]
    fn test_reset_ai_model_restores_the_default() {
        let _guard = MODEL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = AI_MODEL.read().clone();
        *AI_MODEL.write() = "some-custom-model:70b".to_string();
        reset_ai_model();
        assert_eq!(*AI_MODEL.read(), DEFAULT_MODEL);
        assert_eq!(DEFAULT_MODEL, "gemma3:1b");
        *AI_MODEL.write() = saved;
    }

    // -- MODEL_CATALOG + recommendation scorer -----------------

    #[test]
    fn test_model_catalog_invariants() {
        assert!(!MODEL_CATALOG.is_empty());
        for m in MODEL_CATALOG {
            assert!(!m.name.is_empty());
            assert!(!m.description.is_empty());
            assert!(m.min_ram_gb >= 1, "{}", m.name);
            assert!(m.size_gb > 0.0, "{}", m.name);
            assert!(!m.speed.is_empty(), "{}", m.name);
        }
    }

    #[test]
    fn test_recommend_models_returns_five_real_catalog_entries() {
        // A 4 GB host: enough for the light half of the catalog.
        let specs = SystemSpecs {
            total_ram_gb: 4,
            has_gpu: false,
            gpu_name: None,
            gpu_vram_gb: None,
        };
        let recs = recommend_models(&specs);
        assert_eq!(recs.len(), RECOMMENDATION_COUNT);
        for r in &recs {
            assert!(
                MODEL_CATALOG.iter().any(|m| m.name == r.name),
                "{} is not in the catalog",
                r.name
            );
        }
    }

    #[test]
    fn test_recommend_models_never_puts_a_model_that_does_not_fit_first() {
        // 2 GB host: only the <=2 GB entries fit, so the top pick must be one
        // of them and every `fits: false` entry must rank after the fitting
        // ones.
        let specs = SystemSpecs {
            total_ram_gb: 2,
            has_gpu: false,
            gpu_name: None,
            gpu_vram_gb: None,
        };
        let recs = recommend_models(&specs);
        assert_eq!(recs.len(), RECOMMENDATION_COUNT);
        assert!(recs[0].fits, "the best choice must fit this host");
        assert!(recs[0].min_ram_gb <= 2);

        let first_too_big = recs.iter().position(|r| !r.fits).unwrap_or(recs.len());
        for r in &recs[first_too_big..] {
            assert!(!r.fits, "a fitting model cannot rank after a too-big one");
        }
    }

    #[test]
    fn test_recommend_models_always_returns_five_even_on_a_tiny_host() {
        // 1 GB: only the smallest entry fits, the four others are the upgrade
        // path, flagged. The card must never be half empty.
        let specs = SystemSpecs {
            total_ram_gb: 1,
            has_gpu: false,
            gpu_name: None,
            gpu_vram_gb: None,
        };
        let recs = recommend_models(&specs);
        assert_eq!(recs.len(), RECOMMENDATION_COUNT);
        assert!(recs[0].fits);
        assert_eq!(recs[0].min_ram_gb, 1);
        // The non-fitting ones are ordered from the closest to usable.
        let too_big: Vec<u64> = recs
            .iter()
            .filter(|r| !r.fits)
            .map(|r| r.min_ram_gb)
            .collect();
        let mut sorted = too_big.clone();
        sorted.sort_unstable();
        assert_eq!(too_big, sorted);
    }

    #[test]
    fn test_recommend_models_prefers_vram_fit() {
        // A 24 GB GPU with 8 GB of RAM: the GPU decides, so the top pick is a
        // model that needs more RAM than the host has but fits in VRAM.
        let specs = SystemSpecs {
            total_ram_gb: 8,
            has_gpu: true,
            gpu_name: Some("RTX 4090".into()),
            gpu_vram_gb: Some(24),
        };
        let recs = recommend_models(&specs);
        assert_eq!(recs.len(), RECOMMENDATION_COUNT);
        assert!(recs[0].fits);
        assert!(
            recs[0].min_vram_gb.unwrap_or(0) <= 24,
            "the top pick must fit in VRAM"
        );
    }

    #[test]
    fn test_catalog_names_are_unique_and_sized() {
        // Guards the catalog itself: a duplicated name would show the same
        // model twice in the card, and a zero size would break the size chip.
        for (i, m) in MODEL_CATALOG.iter().enumerate() {
            assert!(!m.name.is_empty());
            assert!(m.size_gb > 0.0, "{} has no size", m.name);
            assert!(m.min_ram_gb > 0, "{} has no RAM floor", m.name);
            assert!(
                !MODEL_CATALOG[..i].iter().any(|o| o.name == m.name),
                "{} appears twice",
                m.name
            );
        }
    }

    #[test]
    fn test_recommend_models_prefers_bigger_models_on_a_beefy_host() {
        let big = SystemSpecs {
            total_ram_gb: 64,
            has_gpu: true,
            gpu_name: Some("RTX 4090".into()),
            gpu_vram_gb: Some(24),
        };
        let small = SystemSpecs {
            total_ram_gb: 2,
            has_gpu: false,
            gpu_name: None,
            gpu_vram_gb: None,
        };
        let big_top = recommend_models(&big)[0].min_ram_gb;
        let small_top = recommend_models(&small)[0].min_ram_gb;
        assert!(
            big_top >= small_top,
            "a 64GB+GPU host should not be told to run a smaller model than a 2GB host"
        );
    }

    #[test]
    fn test_detect_system_specs_reads_real_ram() {
        // /proc/meminfo exists on any Linux test host.
        assert!(detect_system_specs().total_ram_gb >= 1);
    }

    // -- Ollama response deserialization ----------------------

    #[test]
    fn test_ollama_chat_response_parses() {
        let raw = r#"{
          "model":"gemma3:1b",
          "created_at":"2026-09-06T12:00:00Z",
          "message":{"role":"assistant","content":"Bonjour !"},
          "done":true,
          "total_duration":123456
        }"#;
        let r: OllamaChatResponse = serde_json::from_str(raw).expect("must parse");
        assert_eq!(r.message.content, "Bonjour !");
        assert_eq!(r.model, "gemma3:1b");
        assert!(r.done);
    }

    #[test]
    fn test_ollama_tags_response_parses_a_model_list() {
        let raw = r#"{
          "models":[
            {"name":"gemma3:1b","modified_at":"2026-09-01T00:00:00Z","size":815319791,
             "digest":"abc","details":{"family":"gemma3"}},
            {"name":"llama3.2:3b","modified_at":"2026-08-01T00:00:00Z","size":2019393792}
          ]
        }"#;
        let r: OllamaTagsResponse = serde_json::from_str(raw).expect("must parse");
        assert_eq!(r.models.len(), 2);
        assert_eq!(r.models[0].name, "gemma3:1b");
        assert_eq!(r.models[0].size, 815319791);
        // `modified_at`/`size` are #[serde(default)] — a sparse entry still parses
        let sparse: OllamaModel = serde_json::from_str(r#"{"name":"x"}"#).unwrap();
        assert_eq!(sparse.name, "x");
        assert_eq!(sparse.size, 0);
    }

    // -- request bodies ---------------------------------------

    #[test]
    fn test_chat_request_optional_fields_default() {
        let req: ChatRequest = serde_json::from_str(r#"{"message":"hi"}"#).unwrap();
        assert_eq!(req.message, "hi");
        assert!(req.conversation_id.is_none());
        assert!(req.history.is_empty());
        assert!(req.language.is_none());

        let full: ChatRequest = serde_json::from_str(
            r#"{"message":"hi","conversation_id":"c1","language":"fr",
                "history":[{"role":"user","content":"a"},{"role":"assistant","content":"b"}]}"#,
        )
        .unwrap();
        assert_eq!(full.history.len(), 2);
        assert_eq!(full.language.as_deref(), Some("fr"));
    }

    #[test]
    fn test_pull_and_set_model_request_bodies() {
        let p: PullModelRequest = serde_json::from_str(r#"{"name":"mistral:7b"}"#).unwrap();
        assert_eq!(p.name, "mistral:7b");
        let s: ModelSetRequest = serde_json::from_str(r#"{"model":"gemma3:4b"}"#).unwrap();
        assert_eq!(s.model, "gemma3:4b");
    }
}
