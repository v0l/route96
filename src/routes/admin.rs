use crate::auth::blossom::BlossomAuth;
use crate::auth::nip98::Nip98Auth;
#[cfg(feature = "labels")]
use crate::background::cleanup::RuleSetting;
use crate::background::cleanup::{RuleInfo, default_heuristics, describe};
#[cfg(feature = "labels")]
use crate::db::LabelModel;
use crate::db::{
    Database, FileStatSort, FileUpload, FileUploadWithStats, Report, ReviewState, SortOrder, User, UserSort, UserSummary,
    WhitelistEntry,
};
use crate::file_stats::FileStats;
use crate::filesystem::TierUsage;
use crate::routes::{AppState, Nip94Event, PagedResult};
use axum::{
    Json, Router,
    extract::{Path, Query, State as AxumState},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use chrono;
use serde::{Deserialize, Serialize};
use sqlx::{Error, QueryBuilder, Row};
use std::sync::Arc;

/// Helper function to deserialize empty strings as None for Option<f32>
#[cfg(feature = "labels")]
fn deserialize_empty_string_as_none<'de, D>(deserializer: D) -> Result<Option<f32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    match opt {
        Some(s) if s.is_empty() => Ok(None),
        Some(s) => s.parse::<f32>().map(Some).map_err(serde::de::Error::custom),
        None => Ok(None),
    }
}

pub fn admin_routes() -> Router<Arc<AppState>> {
    #[allow(unused_mut)]
    let mut router = Router::new()
        .route("/admin/stats", get(admin_stats))
        .route("/admin/background-progress", get(admin_background_progress))
        .route("/setup", post(post_setup))
        .route("/admin/self", get(admin_get_self))
        .route("/user/files", get(user_list_files))
        .route("/admin/files", get(admin_list_files))
        .route("/admin/files/bulk", delete(admin_delete_files_bulk))
        .route(
            "/admin/files/review",
            get(admin_list_pending_review)
                .patch(admin_review_files)
                .delete(admin_delete_files),
        )
        .route("/admin/files/{file_id}/stats", get(admin_file_stats))
        .route("/admin/reports", get(admin_list_reports))
        .route("/admin/reports/grouped", get(admin_list_reports_grouped))
        .route("/admin/reports", delete(admin_acknowledge_reports))
        .route("/admin/reports/bulk", delete(admin_delete_reports_bulk))
        .route("/admin/users", get(admin_list_users))
        .route("/admin/user/{user_pubkey}", get(admin_get_user_info))
        .route("/admin/user/{user_pubkey}/purge", delete(admin_purge_user))
        .route(
            "/admin/user/{user_pubkey}/ban",
            post(admin_ban_user).delete(admin_unban_user),
        )
        .route(
            "/admin/whitelist",
            get(admin_list_whitelist)
                .post(admin_add_whitelist)
                .delete(admin_remove_whitelist),
        )
        .route("/admin/cleanup/rules", get(admin_cleanup_rules))
        .route("/admin/config", get(admin_list_config))
        .route(
            "/admin/config/{key}",
            put(admin_set_config).delete(admin_delete_config),
        );

    #[cfg(feature = "labels")]
    {
        router = router
            .route(
                "/admin/label-models",
                get(admin_list_label_models).post(admin_add_label_model),
            )
            .route(
                "/admin/label-models/{name}",
                delete(admin_remove_label_model),
            )
            .route(
                "/admin/label-flag-terms",
                get(admin_get_label_flag_terms).put(admin_set_label_flag_terms),
            )
            .route(
                "/admin/label-flag-terms",
                delete(admin_delete_label_flag_terms),
            )
            .route(
                "/admin/label-delete-terms",
                get(admin_get_label_delete_terms)
                    .put(admin_set_label_delete_terms)
                    .delete(admin_delete_label_delete_terms),
            )
            .route("/admin/label-deletions", get(admin_list_label_deletions))
            .route(
                "/admin/label-deletions/purge",
                get(admin_count_label_purge).post(admin_purge_label),
            )
            .route(
                "/admin/label-deletions/sweep",
                post(admin_sweep_label_deletions),
            );
    }

    #[cfg(feature = "media-compression")]
    {
        router = router.route("/admin/files/{file_id}/similar", get(admin_similar_files));
    }

    router
}

#[derive(Serialize, Default)]
struct AdminResponseBase<T> {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<T>,
}

enum AdminResponse<T> {
    GenericError(Json<AdminResponseBase<T>>),
    Ok(Json<AdminResponseBase<T>>),
}

impl<T> AdminResponse<T>
where
    T: Serialize,
{
    pub fn error(msg: &str) -> Self {
        Self::GenericError(Json(AdminResponseBase {
            status: "error".to_string(),
            message: Some(msg.to_string()),
            data: None,
        }))
    }

    pub fn success(msg: T) -> Self {
        Self::Ok(Json(AdminResponseBase {
            status: "success".to_string(),
            message: None,
            data: Some(msg),
        }))
    }
}

impl<T> IntoResponse for AdminResponse<T>
where
    T: Serialize,
{
    fn into_response(self) -> Response {
        match self {
            AdminResponse::GenericError(json) => {
                (StatusCode::INTERNAL_SERVER_ERROR, json).into_response()
            }
            AdminResponse::Ok(json) => (StatusCode::OK, json).into_response(),
        }
    }
}

#[derive(Serialize)]
pub struct SelfUser {
    pub is_admin: bool,
    pub setup_mode: bool,
    pub file_count: u64,
    pub total_size: u64,
    #[cfg(feature = "payments")]
    pub paid_until: u64,
    #[cfg(feature = "payments")]
    pub quota: u64,
    #[cfg(feature = "payments")]
    pub free_quota: u64,
    #[cfg(feature = "payments")]
    pub total_available_quota: u64,
}

/// Request body for `POST /setup`.
#[derive(Deserialize)]
struct SetupRequest {
    /// The public-facing base URL for this server (e.g. `"https://cdn.example.com"`).
    pub public_url: String,
    /// Maximum file upload size in bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_upload_bytes: Option<u64>,
}

#[derive(Serialize)]
pub struct Route96File {
    #[serde(flatten)]
    pub inner: Nip94Event,
    pub uploader: Vec<String>,
    pub stats: FileStats,
}

/// A file entry returned by the user-facing list endpoint.
///
/// Similar to [`Route96File`] but without the `uploader` field — callers
/// are always the owner by definition.
#[derive(Serialize)]
pub struct UserFile {
    #[serde(flatten)]
    pub inner: Nip94Event,
    pub stats: FileStats,
}

#[derive(Serialize)]
pub struct AdminUserInfo {
    pub pubkey: String,
    pub is_admin: bool,
    pub banned: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ban_reason: Option<String>,
    pub file_count: u64,
    pub total_size: u64,
    pub created: String,
    #[cfg(feature = "payments")]
    pub paid_until: u64,
    #[cfg(feature = "payments")]
    pub quota: u64,
    #[cfg(feature = "payments")]
    pub free_quota: u64,
    #[cfg(feature = "payments")]
    pub total_available_quota: u64,
    #[cfg(feature = "payments")]
    pub payments: Vec<crate::db::Payment>,
    pub files: PagedResult<Route96File>,
}

/// Shared request body for batch file operations.
#[derive(Deserialize)]
struct AdminFileIdsBody {
    ids: Vec<String>,
}

impl AdminFileIdsBody {
    /// Decode all hex IDs, returning an error string on the first invalid one.
    fn decode(&self) -> Result<Vec<Vec<u8>>, String> {
        self.ids
            .iter()
            .map(|id| hex::decode(id).map_err(|_| format!("Invalid file id: {}", id)))
            .collect()
    }
}

/// Shared request body for batch report operations.
#[derive(Deserialize)]
struct AdminReportIdsBody {
    ids: Vec<u64>,
}

/// Verify the request comes from an admin. Returns the user on success.
async fn require_admin(auth: &Nip98Auth, db: &Database) -> Result<User, String> {
    let pubkey_vec = auth.event.pubkey.to_bytes().to_vec();
    let user = db
        .get_user(&pubkey_vec)
        .await
        .map_err(|_| "User not found".to_string())?;
    if !user.is_admin {
        return Err("User is not an admin".to_string());
    }
    if user.banned {
        return Err("User is banned".to_string());
    }
    Ok(user)
}

/// Request query parameters for `/admin/stats`.
#[derive(Deserialize)]
struct AdminStatsQuery {
    #[serde(default = "default_days")]
    days: u32,
}

fn default_days() -> u32 {
    30
}

/// Daily stat entry for time series data.
/// Progress entry for a single background processing task.
#[derive(Serialize)]
struct BackgroundTaskProgress {
    /// Human-readable task name (e.g. "media_metadata", "phash", "labels:vit224").
    task: String,
    /// Number of files still pending processing.
    pending: i64,
    /// Total number of files this task applies to.
    total: i64,
    /// Completion percentage (0.0 – 100.0).
    percent: f64,
}

/// Response for `GET /admin/background-progress`.
#[derive(Serialize)]
struct BackgroundProgressResponse {
    /// Per-task progress breakdown.
    tasks: Vec<BackgroundTaskProgress>,
    /// Total pending across all tasks (files may appear in multiple tasks).
    total_pending: i64,
    /// Overall completion percentage across all tasks.
    total_percent: f64,
}

#[derive(Serialize)]
struct DailyStat {
    date: String,
    uploads: u64,
    bytes: u64,
}

/// Response for `/admin/stats` endpoint.
#[derive(Serialize)]
struct AdminStatsResponse {
    days: u32,
    stats: Vec<DailyStat>,
    storage: Option<TierUsage>,
}

const TIER_USAGE_TTL: std::time::Duration = std::time::Duration::from_secs(600);

static TIER_USAGE_CACHE: tokio::sync::Mutex<Option<(std::time::Instant, TierUsage)>> =
    tokio::sync::Mutex::const_new(None);

async fn cached_tier_usage(state: &AppState) -> Option<TierUsage> {
    let mut cache = TIER_USAGE_CACHE.lock().await;
    if let Some((at, usage)) = cache.as_ref()
        && at.elapsed() < TIER_USAGE_TTL
    {
        return Some(usage.clone());
    }
    match state.fs.tier_usage(&state.db).await {
        Ok(usage) => {
            *cache = Some((std::time::Instant::now(), usage.clone()));
            Some(usage)
        }
        Err(e) => {
            log::error!("Failed to compute storage tier usage: {}", e);
            None
        }
    }
}

/// `GET /admin/stats` — return time series data for admin dashboard.
///
/// Returns the number of uploads and total bytes uploaded for each day
/// over the past N days (default 30 days).
async fn admin_stats(
    auth: Nip98Auth,
    Query(params): Query<AdminStatsQuery>,
    AxumState(state): AxumState<Arc<AppState>>,
) -> AdminResponse<AdminStatsResponse> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    let days = params.days.min(365);

    let query = "SELECT 
            DATE(created) as date,
            COUNT(*) as uploads,
            CAST(COALESCE(SUM(size), 0) AS SIGNED) as bytes
        FROM uploads
        WHERE created >= DATE_SUB(CURDATE(), INTERVAL ? DAY)
        GROUP BY DATE(created)
        ORDER BY date ASC".to_string();

    let rows = sqlx::query(&query)
        .bind(days as i32)
        .fetch_all(&state.db.pool)
        .await;

    let rows = match rows {
        Ok(rows) => rows,
        Err(e) => {
            return AdminResponse::error(&format!("Failed to fetch stats: {}", e));
        }
    };

    let mut stats = Vec::new();
    for row in rows {
        let date: chrono::NaiveDate = row.get("date");
        let uploads: i64 = row.get("uploads");
        let bytes: i64 = row.get("bytes");

        stats.push(DailyStat {
            date: date.format("%Y-%m-%d").to_string(),
            uploads: uploads as u64,
            bytes: bytes as u64,
        });
    }

    let storage = cached_tier_usage(&state).await;
    AdminResponse::success(AdminStatsResponse {
        days,
        stats,
        storage,
    })
}

/// `GET /admin/background-progress` — return progress of background processing
/// tasks (media metadata, phash, labeling).
async fn admin_background_progress(
    auth: Nip98Auth,
    AxumState(state): AxumState<Arc<AppState>>,
) -> AdminResponse<BackgroundProgressResponse> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    let mut tasks: Vec<BackgroundTaskProgress> = Vec::new();

    // Media metadata progress
    match (
        state.db.count_missing_media_metadata().await,
        state.db.count_media_files().await,
    ) {
        (Ok(pending), Ok(total)) => {
            let percent = if total > 0 {
                ((total - pending) as f64 / total as f64) * 100.0
            } else {
                100.0
            };
            tasks.push(BackgroundTaskProgress {
                task: "media_metadata".to_string(),
                pending,
                total,
                percent,
            });
        }
        (Err(e), _) | (_, Err(e)) => {
            log::warn!("Failed to query media metadata progress: {}", e);
        }
    }

    #[cfg(feature = "media-compression")]
    {
        // PHash progress
        match (
            state.db.count_images_missing_phash().await,
            state.db.count_images().await,
        ) {
            (Ok(pending), Ok(total)) => {
                let percent = if total > 0 {
                    ((total - pending) as f64 / total as f64) * 100.0
                } else {
                    100.0
                };
                tasks.push(BackgroundTaskProgress {
                    task: "phash".to_string(),
                    pending,
                    total,
                    percent,
                });
            }
            (Err(e), _) | (_, Err(e)) => {
                log::warn!("Failed to query phash progress: {}", e);
            }
        }
    }

    #[cfg(feature = "labels")]
    {
        // Per-model labeling progress
        match state.db.get_label_models().await {
            Ok(models) => {
                let media_total = state.db.count_media_files().await.unwrap_or(0);
                for model in &models {
                    match state.db.count_files_missing_labels(&model.name).await {
                        Ok(pending) => {
                            let total = media_total;
                            let percent = if total > 0 {
                                ((total - pending) as f64 / total as f64) * 100.0
                            } else {
                                100.0
                            };
                            tasks.push(BackgroundTaskProgress {
                                task: format!("labels:{}", model.name),
                                pending,
                                total,
                                percent,
                            });
                        }
                        Err(e) => {
                            log::warn!(
                                "Failed to query label progress for model '{}': {}",
                                model.name,
                                e
                            );
                        }
                    }
                }
            }
            Err(e) => {
                log::warn!("Failed to query label models: {}", e);
            }
        }
    }

    let total_pending: i64 = tasks.iter().map(|t| t.pending).sum();
    let total_applicable: i64 = tasks.iter().map(|t| t.total).sum();
    let total_percent = if total_applicable > 0 {
        ((total_applicable - total_pending) as f64 / total_applicable as f64) * 100.0
    } else {
        100.0
    };

    AdminResponse::success(BackgroundProgressResponse {
        tasks,
        total_pending,
        total_percent,
    })
}

async fn admin_get_self(
    auth: Nip98Auth,
    AxumState(state): AxumState<Arc<AppState>>,
) -> AdminResponse<SelfUser> {
    let pubkey_vec = auth.event.pubkey.to_bytes().to_vec();
    // Upsert so that the very first caller gets created (and auto-promoted to
    // admin by upsert_user's id=1 logic) before we read their record back.
    if let Err(e) = state.db.upsert_user(&pubkey_vec).await {
        return AdminResponse::error(&format!("Failed to upsert user: {}", e));
    }
    let setup_mode = state.is_setup_mode().await;
    match state.db.get_user(&pubkey_vec).await {
        Ok(user) => {
            let s = match state.db.get_user_stats(user.id).await {
                Ok(r) => r,
                Err(e) => {
                    return AdminResponse::error(&format!("Failed to load user stats: {}", e));
                }
            };

            #[cfg(feature = "payments")]
            let (free_quota, total_available_quota) = {
                if let Some(payment_config) = &state.settings().await.payments {
                    let free_quota = payment_config.free_quota_bytes.unwrap_or(104857600);
                    let mut total_available = free_quota;

                    // Add paid quota if still valid
                    if let Some(paid_until) = &user.paid_until
                        && *paid_until > chrono::Utc::now()
                    {
                        total_available += user.paid_size;
                    }

                    (free_quota, total_available)
                } else {
                    // No payments config - quota disabled
                    (0, 0)
                }
            };

            AdminResponse::success(SelfUser {
                is_admin: user.is_admin,
                setup_mode,
                file_count: s.file_count,
                total_size: s.total_size,
                #[cfg(feature = "payments")]
                paid_until: if let Some(u) = &user.paid_until {
                    u.timestamp() as u64
                } else {
                    0
                },
                #[cfg(feature = "payments")]
                quota: user.paid_size,
                #[cfg(feature = "payments")]
                free_quota,
                #[cfg(feature = "payments")]
                total_available_quota,
            })
        }
        Err(_) => AdminResponse::error("User not found"),
    }
}

/// `POST /setup` — complete initial server setup.
///
/// Only works while the server is in setup mode (no users registered yet).
/// Saves the provided configuration values to the database so they take
/// effect immediately without a server restart.
async fn post_setup(
    auth: Nip98Auth,
    AxumState(state): AxumState<Arc<AppState>>,
    Json(body): Json<SetupRequest>,
) -> AdminResponse<()> {
    if !state.is_setup_mode().await {
        return AdminResponse::error("Server is already configured");
    }

    // Validate public_url
    let public_url = body.public_url.trim().trim_end_matches('/');
    if public_url.is_empty() {
        return AdminResponse::error("public_url cannot be empty");
    }
    if !public_url.starts_with("http://") && !public_url.starts_with("https://") {
        return AdminResponse::error("public_url must start with http:// or https://");
    }

    // Create the submitting user and promote them to admin atomically — the
    // is_admin flag is only set if no admin exists yet, so a concurrent
    // request can't also win the race.
    let pubkey_vec = auth.event.pubkey.to_bytes().to_vec();
    match state.db.upsert_first_admin(&pubkey_vec).await {
        Ok((_, true)) => {}
        Ok((_, false)) => return AdminResponse::error("Server is already configured"),
        Err(e) => return AdminResponse::error(&format!("Failed to create user: {}", e)),
    }

    if let Err(e) = state.db.config_set("public_url", public_url).await {
        return AdminResponse::error(&format!("Failed to save public_url: {}", e));
    }

    if let Some(max_bytes) = body.max_upload_bytes
        && let Err(e) = state
            .db
            .config_set("max_upload_bytes", &max_bytes.to_string())
            .await
    {
        return AdminResponse::error(&format!("Failed to save max_upload_bytes: {}", e));
    }

    state.reload_config().await;
    AdminResponse::success(())
}

#[derive(Deserialize)]
struct AdminListFilesQuery {
    #[serde(default)]
    page: u32,
    #[serde(default = "default_count")]
    count: u32,
    mime_type: Option<String>,
    /// Filter to files that have at least one label containing this substring
    /// (case-insensitive). Only available when the `labels` feature is enabled.
    label: Option<String>,
    #[serde(default)]
    sort: FileStatSort,
    #[serde(default)]
    order: SortOrder,
}

fn default_count() -> u32 {
    50
}

async fn admin_list_files(
    auth: Nip98Auth,
    Query(params): Query<AdminListFilesQuery>,
    AxumState(state): AxumState<Arc<AppState>>,
) -> AdminResponse<PagedResult<Route96File>> {
    let server_count = params.count.clamp(1, 5_000);

    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }
    match state
        .db
        .list_all_files(
            params.page * server_count,
            server_count,
            params.mime_type,
            params.label,
            params.sort,
            params.order,
        )
        .await
    {
        Ok((files, count)) => {
            let settings = state.settings().await;
            AdminResponse::success(PagedResult {
                count: files.len() as u32,
                page: params.page,
                total: count as u32,
                files: files
                    .into_iter()
                    .map(|(upload, stats, owners)| Route96File {
                        stats,
                        inner: Nip94Event::from_upload(&settings, &upload),
                        uploader: owners.into_iter().map(|u| hex::encode(&u.pubkey)).collect(),
                    })
                    .collect(),
            })
        }
        Err(e) => AdminResponse::error(&format!("Could not list files: {}", e)),
    }
}

/// Query parameters for `GET /user/files`.
#[derive(Deserialize)]
struct UserListFilesQuery {
    #[serde(default)]
    page: u32,
    #[serde(default = "default_count")]
    count: u32,
    mime_type: Option<String>,
    /// Filter to files that have at least one label containing this substring
    /// (case-insensitive). Only available when the `labels` feature is enabled.
    label: Option<String>,
    #[serde(default)]
    sort: FileStatSort,
    #[serde(default)]
    order: SortOrder,
}

/// `GET /user/files` — list the authenticated user's own files with full
/// metadata and access statistics.
///
/// This endpoint is the non-admin equivalent of `GET /admin/files`.  It
/// returns the same rich per-file information (NIP-94 tags, dimensions,
/// duration, labels, …) plus download statistics, but is scoped to the
/// calling user's files rather than the entire server.
async fn user_list_files(
    auth: BlossomAuth,
    Query(params): Query<UserListFilesQuery>,
    AxumState(state): AxumState<Arc<AppState>>,
) -> AdminResponse<PagedResult<UserFile>> {
    let pubkey_vec = auth.event.pubkey.to_bytes().to_vec();
    let server_count = params.count.clamp(1, 5_000);

    match state
        .db
        .list_files_with_stats(
            &pubkey_vec,
            params.page * server_count,
            server_count,
            crate::db::FileListFilter {
                mime_type: params.mime_type,
                label: params.label,
            },
            params.sort,
            params.order,
        )
        .await
    {
        Ok((files, total)) => {
            let settings = state.settings().await;
            AdminResponse::success(PagedResult {
                count: files.len() as u32,
                page: params.page,
                total: total as u32,
                files: files
                    .into_iter()
                    .map(|(upload, stats)| UserFile {
                        inner: Nip94Event::from_upload(&settings, &upload),
                        stats,
                    })
                    .collect(),
            })
        }
        Err(e) => AdminResponse::error(&format!("Could not list files: {}", e)),
    }
}

#[derive(Deserialize)]
struct AdminListReportsQuery {
    #[serde(default)]
    page: u32,
    #[serde(default = "default_count")]
    count: u32,
}

async fn admin_list_reports(
    auth: Nip98Auth,
    Query(params): Query<AdminListReportsQuery>,
    AxumState(state): AxumState<Arc<AppState>>,
) -> AdminResponse<PagedResult<Report>> {
    let server_count = params.count.clamp(1, 5_000);

    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    match state
        .db
        .list_reports(params.page * server_count, server_count)
        .await
    {
        Ok((reports, total_count)) => AdminResponse::success(PagedResult {
            count: reports.len() as u32,
            page: params.page,
            total: total_count as u32,
            files: reports,
        }),
        Err(e) => AdminResponse::error(&format!("Could not list reports: {}", e)),
    }
}

/// DELETE /admin/reports — acknowledge (dismiss) reports by ID
async fn admin_acknowledge_reports(
    auth: Nip98Auth,
    AxumState(state): AxumState<Arc<AppState>>,
    Json(body): Json<AdminReportIdsBody>,
) -> AdminResponse<()> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    if let Err(e) = state.db.mark_reports_reviewed(&body.ids).await {
        return AdminResponse::error(&format!("Failed to acknowledge reports: {}", e));
    }

    AdminResponse::success(())
}

/// DELETE /admin/reports/bulk — delete multiple reports by ID
async fn admin_delete_reports_bulk(
    auth: Nip98Auth,
    AxumState(state): AxumState<Arc<AppState>>,
    Json(body): Json<AdminReportIdsBody>,
) -> AdminResponse<()> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    if let Err(e) = state.db.delete_reports(&body.ids).await {
        return AdminResponse::error(&format!("Failed to delete reports: {}", e));
    }

    AdminResponse::success(())
}

/// GET /admin/reports/grouped — list reports grouped by file_id
/// Returns aggregated report data with count of reports per file
#[derive(Serialize)]
struct GroupedReport {
    file_id: String,
    report_count: u32,
    latest_report_id: u64,
    reporter_pubkey: String,
    uploaders: Vec<String>,
    reason: String,
    created: String,
}

async fn admin_list_reports_grouped(
    auth: Nip98Auth,
    Query(params): Query<AdminListReportsQuery>,
    AxumState(state): AxumState<Arc<AppState>>,
) -> AdminResponse<PagedResult<GroupedReport>> {
    let server_count = params.count.clamp(1, 5_000);

    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    match state
        .db
        .list_reports_grouped(params.page * server_count, server_count)
        .await
    {
        Ok((reports, total_count)) => {
            let ids: Vec<&[u8]> = reports.iter().map(|r| r.file_id.as_slice()).collect();
            let mut owners = state.db.get_file_owners_batch(&ids).await.unwrap_or_default();
            AdminResponse::success(PagedResult {
                count: reports.len() as u32,
                page: params.page,
                total: total_count as u32,
                files: reports
                    .into_iter()
                    .map(|r| GroupedReport {
                        uploaders: owners
                            .remove(&r.file_id)
                            .unwrap_or_default()
                            .iter()
                            .map(|u| hex::encode(&u.pubkey))
                            .collect(),
                        file_id: hex::encode(&r.file_id),
                        report_count: r.report_count,
                        latest_report_id: r.latest_report_id,
                        reporter_pubkey: hex::encode(&r.reporter_pubkey),
                        reason: r.reason,
                        created: r.created.to_rfc3339(),
                    })
                    .collect(),
            })
        }
        Err(e) => AdminResponse::error(&format!("Could not list reports: {}", e)),
    }
}

#[derive(Deserialize)]
struct AdminListUsersQuery {
    #[serde(default)]
    page: u32,
    #[serde(default = "default_count")]
    count: u32,
    #[serde(default)]
    sort: UserSort,
    #[serde(default)]
    order: SortOrder,
    #[serde(default)]
    banned: bool,
    #[serde(default)]
    with_balance: bool,
}

async fn admin_list_users(
    auth: Nip98Auth,
    Query(params): Query<AdminListUsersQuery>,
    AxumState(state): AxumState<Arc<AppState>>,
) -> AdminResponse<PagedResult<UserSummary>> {
    let server_count = params.count.clamp(1, 500);

    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    match state
        .db
        .list_users(
            params.sort,
            params.order,
            params.banned,
            params.with_balance,
            params.page * server_count,
            server_count,
        )
        .await
    {
        Ok((users, total)) => AdminResponse::success(PagedResult {
            count: users.len() as u32,
            page: params.page,
            total: total as u32,
            files: users,
        }),
        Err(e) => AdminResponse::error(&format!("Could not list users: {}", e)),
    }
}

#[derive(Deserialize)]
struct AdminGetUserInfoQuery {
    page: Option<u32>,
    count: Option<u32>,
}

async fn admin_get_user_info(
    auth: Nip98Auth,
    Path(user_pubkey): Path<String>,
    Query(params): Query<AdminGetUserInfoQuery>,
    AxumState(state): AxumState<Arc<AppState>>,
) -> AdminResponse<AdminUserInfo> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    // Parse target user pubkey
    let target_pubkey = match hex::decode(&user_pubkey) {
        Ok(pk) => pk,
        Err(_) => return AdminResponse::error("Invalid pubkey format"),
    };

    // Get target user
    let target_user = match state.db.get_user(&target_pubkey).await {
        Ok(user) => user,
        Err(_) => return AdminResponse::error("Target user not found"),
    };

    // Get user stats
    let user_stats = match state.db.get_user_stats(target_user.id).await {
        Ok(stats) => stats,
        Err(e) => return AdminResponse::error(&format!("Failed to load user stats: {}", e)),
    };

    // Get user files with pagination
    let page = params.page.unwrap_or(0);
    let count = params.count.unwrap_or(50).clamp(1, 100);
    let (files, total_files) = match state
        .db
        .list_files(&target_pubkey, page * count, count)
        .await
    {
        Ok((files, total)) => (files, total),
        Err(e) => return AdminResponse::error(&format!("Failed to load user files: {}", e)),
    };

    let ids: Vec<&[u8]> = files.iter().map(|f| f.id.as_slice()).collect();
    let stats_map = state
        .db
        .get_file_stats_batch(&ids)
        .await
        .unwrap_or_default();
    let settings = state.settings().await;
    let files_result = PagedResult {
        count: files.len() as u32,
        page,
        total: total_files as u32,
        files: files
            .into_iter()
            .map(|f| Route96File {
                stats: stats_map.get(f.id.as_slice()).cloned().unwrap_or_default(),
                inner: Nip94Event::from_upload(&settings, &f),
                uploader: vec![hex::encode(&target_pubkey)],
            })
            .collect(),
    };

    #[cfg(feature = "payments")]
    let (free_quota, total_available_quota, payments) = {
        if let Some(payment_config) = &settings.payments {
            let free_quota = payment_config.free_quota_bytes.unwrap_or(104857600);
            let mut total_available = free_quota;

            // Add paid quota if still valid
            if let Some(paid_until) = &target_user.paid_until
                && *paid_until > chrono::Utc::now()
            {
                total_available += target_user.paid_size;
            }

            let payments = state
                .db
                .get_user_payments(target_user.id)
                .await
                .unwrap_or_default();

            (free_quota, total_available, payments)
        } else {
            // No payments config - quota disabled
            (0, 0, vec![])
        }
    };

    AdminResponse::success(AdminUserInfo {
        pubkey: hex::encode(&target_pubkey),
        is_admin: target_user.is_admin,
        banned: target_user.banned,
        ban_reason: target_user.ban_reason.clone(),
        file_count: user_stats.file_count,
        total_size: user_stats.total_size,
        created: target_user.created.to_rfc3339(),
        #[cfg(feature = "payments")]
        paid_until: if let Some(u) = &target_user.paid_until {
            u.timestamp() as u64
        } else {
            0
        },
        #[cfg(feature = "payments")]
        quota: target_user.paid_size,
        #[cfg(feature = "payments")]
        free_quota,
        #[cfg(feature = "payments")]
        total_available_quota,
        #[cfg(feature = "payments")]
        payments,
        files: files_result,
    })
}

/// Request body for `POST /admin/user/{pubkey}/ban`.
#[derive(Deserialize, Default)]
struct AdminBanUserBody {
    #[serde(default)]
    reason: Option<String>,
}

/// POST /admin/user/{pubkey}/ban — block a pubkey from all authenticated writes
async fn admin_ban_user(
    auth: Nip98Auth,
    Path(user_pubkey): Path<String>,
    AxumState(state): AxumState<Arc<AppState>>,
    body: Option<Json<AdminBanUserBody>>,
) -> AdminResponse<()> {
    let admin = match require_admin(&auth, &state.db).await {
        Ok(u) => u,
        Err(e) => return AdminResponse::error(&e),
    };

    let target_pubkey = match hex::decode(&user_pubkey) {
        Ok(pk) => pk,
        Err(_) => return AdminResponse::error("Invalid pubkey format"),
    };

    if target_pubkey == admin.pubkey {
        return AdminResponse::error("You cannot ban yourself");
    }

    // Banning an admin would let one operator lock out another; demote first.
    if let Ok(target) = state.db.get_user(&target_pubkey).await
        && target.is_admin
    {
        return AdminResponse::error("Cannot ban an admin user");
    }

    let reason = body
        .map(|Json(b)| b.reason)
        .unwrap_or_default()
        .filter(|r| !r.trim().is_empty());

    match state.db.ban_user(&target_pubkey, reason.as_deref()).await {
        Ok(()) => AdminResponse::Ok(Json(AdminResponseBase {
            status: "success".to_string(),
            message: Some(format!("Banned {}", user_pubkey)),
            data: None,
        })),
        Err(e) => AdminResponse::error(&format!("Failed to ban user: {}", e)),
    }
}

/// DELETE /admin/user/{pubkey}/ban — lift a ban
async fn admin_unban_user(
    auth: Nip98Auth,
    Path(user_pubkey): Path<String>,
    AxumState(state): AxumState<Arc<AppState>>,
) -> AdminResponse<()> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    let target_pubkey = match hex::decode(&user_pubkey) {
        Ok(pk) => pk,
        Err(_) => return AdminResponse::error("Invalid pubkey format"),
    };

    match state.db.unban_user(&target_pubkey).await {
        Ok(()) => AdminResponse::Ok(Json(AdminResponseBase {
            status: "success".to_string(),
            message: Some(format!("Unbanned {}", user_pubkey)),
            data: None,
        })),
        Err(e) => AdminResponse::error(&format!("Failed to unban user: {}", e)),
    }
}

async fn admin_purge_user(
    auth: Nip98Auth,
    Path(user_pubkey): Path<String>,
    AxumState(state): AxumState<Arc<AppState>>,
) -> AdminResponse<()> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    // Parse target user pubkey
    let target_pubkey = match hex::decode(&user_pubkey) {
        Ok(pk) => pk,
        Err(_) => return AdminResponse::error("Invalid pubkey format"),
    };

    // Bulk-delete DB records and get back the file IDs to remove from disk
    let file_ids = match state.db.purge_user_files(&target_pubkey).await {
        Ok(ids) => ids,
        Err(e) => return AdminResponse::error(&format!("Failed to purge user files: {}", e)),
    };

    let count = file_ids.len();

    // Delete physical files in the background so we can return immediately
    let fs = state.fs.clone();
    tokio::spawn(async move {
        for id in file_ids {
            if let Err(e) = fs.delete(&id).await {
                log::warn!("Failed to delete physical file {}: {}", hex::encode(&id), e);
            }
        }
    });

    AdminResponse::Ok(Json(AdminResponseBase {
        status: "success".to_string(),
        message: Some(format!("Deleting {} files", count)),
        data: None,
    }))
}

#[derive(Deserialize)]
struct AdminListPendingReviewQuery {
    #[serde(default)]
    page: u32,
    #[serde(default = "default_count")]
    count: u32,
}

async fn admin_list_pending_review(
    auth: Nip98Auth,
    Query(params): Query<AdminListPendingReviewQuery>,
    AxumState(state): AxumState<Arc<AppState>>,
) -> AdminResponse<PagedResult<Route96File>> {
    let server_count = params.count.clamp(1, 5_000);

    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    match state
        .db
        .list_files_pending_review(params.page * server_count, server_count)
        .await
    {
        Ok((files, total)) => {
            let ids: Vec<&[u8]> = files.iter().map(|f| f.0.id.as_slice()).collect();
            let stats_map = state
                .db
                .get_file_stats_batch(&ids)
                .await
                .unwrap_or_default();
            let settings = state.settings().await;
            AdminResponse::success(PagedResult {
                count: files.len() as u32,
                page: params.page,
                total: total as u32,
                files: files
                    .into_iter()
                    .map(|f| Route96File {
                        stats: stats_map
                            .get(f.0.id.as_slice())
                            .cloned()
                            .unwrap_or_default(),
                        inner: Nip94Event::from_upload(&settings, &f.0),
                        uploader: f.1.into_iter().map(|u| hex::encode(&u.pubkey)).collect(),
                    })
                    .collect(),
            })
        }
        Err(e) => AdminResponse::error(&format!("Could not list pending review files: {}", e)),
    }
}

/// PATCH /admin/files/review — mark files as reviewed (clears flag)
async fn admin_review_files(
    auth: Nip98Auth,
    AxumState(state): AxumState<Arc<AppState>>,
    Json(body): Json<AdminFileIdsBody>,
) -> AdminResponse<()> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    let ids = match body.decode() {
        Ok(ids) => ids,
        Err(e) => return AdminResponse::error(&e),
    };

    if let Err(e) = state
        .db
        .set_files_review_state(&ids, ReviewState::Reviewed)
        .await
    {
        return AdminResponse::error(&format!("Failed to review files: {}", e));
    }

    AdminResponse::success(())
}

/// DELETE /admin/files/review — ban files and remove from disk
async fn admin_delete_files(
    auth: Nip98Auth,
    AxumState(state): AxumState<Arc<AppState>>,
    Json(body): Json<AdminFileIdsBody>,
) -> AdminResponse<()> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    let ids = match body.decode() {
        Ok(ids) => ids,
        Err(e) => return AdminResponse::error(&e),
    };

    // Ban all files in one transaction (ownership + tombstone).
    if let Err(e) = state.db.ban_files(&ids).await {
        return AdminResponse::error(&format!("Failed to ban files: {}", e));
    }

    // Remove physical files (best-effort, DB is already updated).
    for id in &ids {
        if let Err(e) = state.fs.delete(id).await {
            log::warn!("Could not remove file from disk {}: {}", hex::encode(id), e);
        }
    }

    AdminResponse::success(())
}

/// DELETE /admin/files/bulk — ban multiple files by ID (bulk action for main file list)
async fn admin_delete_files_bulk(
    auth: Nip98Auth,
    AxumState(state): AxumState<Arc<AppState>>,
    Json(body): Json<AdminFileIdsBody>,
) -> AdminResponse<()> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    let ids = match body.decode() {
        Ok(ids) => ids,
        Err(e) => return AdminResponse::error(&e),
    };

    // Ban all files in one transaction (ownership + tombstone).
    if let Err(e) = state.db.ban_files(&ids).await {
        return AdminResponse::error(&format!("Failed to ban files: {}", e));
    }

    // Remove physical files (best-effort, DB is already updated).
    for id in &ids {
        if let Err(e) = state.fs.delete(id).await {
            log::warn!("Could not remove file from disk {}: {}", hex::encode(id), e);
        }
    }

    AdminResponse::success(())
}

/// Query params for the similar-files endpoint.
#[cfg(feature = "media-compression")]
#[derive(Deserialize)]
struct AdminSimilarFilesQuery {
    /// Maximum Hamming distance (default: `MAX_HAMMING_DISTANCE`).
    distance: Option<u32>,
}

#[cfg(feature = "media-compression")]
#[derive(Serialize)]
struct SimilarFile {
    #[serde(flatten)]
    pub inner: Nip94Event,
    /// Hamming distance from the query image's pHash.
    pub distance: u32,
}

/// GET /admin/files/{file_id}/similar
///
/// Returns files whose perceptual hash is within `distance` Hamming bits of
/// the queried file (default: `MAX_HAMMING_DISTANCE` = 10).
/// Requires admin auth.
#[cfg(feature = "media-compression")]
async fn admin_similar_files(
    auth: Nip98Auth,
    Path(file_id): Path<String>,
    Query(params): Query<AdminSimilarFilesQuery>,
    AxumState(state): AxumState<Arc<AppState>>,
) -> AdminResponse<Vec<SimilarFile>> {
    use crate::phash::MAX_HAMMING_DISTANCE;

    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    let id = match hex::decode(&file_id) {
        Ok(id) => id,
        Err(_) => return AdminResponse::error("Invalid file id"),
    };

    let max_dist = params.distance.unwrap_or(MAX_HAMMING_DISTANCE);

    let query_hash = match state.db.get_phash(&id).await {
        Ok(Some(h)) => h,
        Ok(None) => return AdminResponse::error("No perceptual hash for this file yet"),
        Err(e) => return AdminResponse::error(&format!("DB error: {}", e)),
    };

    let candidates = match state
        .db
        .find_similar_images(&query_hash, max_dist, Some(&id))
        .await
    {
        Ok(c) => c,
        Err(e) => return AdminResponse::error(&format!("DB error: {}", e)),
    };

    // Fetch all candidate uploads in one query instead of N+1 lookups.
    let candidate_ids: Vec<&[u8]> = candidates.iter().map(|(id, _)| id.as_slice()).collect();
    let uploads = match state.db.get_files_batch(&candidate_ids).await {
        Ok(u) => u,
        Err(e) => return AdminResponse::error(&format!("DB error: {}", e)),
    };

    let settings = state.settings().await;
    let mut results = Vec::with_capacity(candidates.len());
    for (file_id_bytes, dist) in candidates {
        if let Some(upload) = uploads.get(&file_id_bytes) {
            results.push(SimilarFile {
                inner: Nip94Event::from_upload(&settings, upload),
                distance: dist,
            });
        }
    }

    AdminResponse::success(results)
}

/// GET /admin/files/{file_id}/stats
///
/// Returns persisted access statistics (last access time and cumulative egress
/// bytes) for a single file.  Requires admin auth.
async fn admin_file_stats(
    auth: Nip98Auth,
    Path(file_id): Path<String>,
    AxumState(state): AxumState<Arc<AppState>>,
) -> AdminResponse<FileStats> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    let id = match hex::decode(&file_id) {
        Ok(id) => id,
        Err(_) => return AdminResponse::error("Invalid file id"),
    };

    match state.db.get_file_stats(&id).await {
        Ok(Some(stats)) => AdminResponse::success(stats),
        Ok(None) => AdminResponse::success(FileStats {
            last_accessed: None,
            egress_bytes: 0,
        }),
        Err(e) => AdminResponse::error(&format!("DB error: {}", e)),
    }
}

impl Database {
    /// Build the shared WHERE clause for `list_all_files` queries.
    fn build_all_files_where<'a>(
        qb: &mut QueryBuilder<'a, sqlx::MySql>,
        mime_type: &'a Option<String>,
        label: &'a [Vec<String>],
    ) {
        if let Some(m) = mime_type {
            qb.push("and u.mime_type like ");
            qb.push_bind(format!("%{}%", m));
            qb.push(" ");
        }
        Self::push_label_combination(qb, label, "u");
    }

    pub async fn list_all_files(
        &self,
        offset: u32,
        limit: u32,
        mime_type: Option<String>,
        label: Option<String>,
        sort: FileStatSort,
        order: SortOrder,
    ) -> Result<(Vec<(FileUpload, FileStats, Vec<User>)>, i64), Error> {
        let Some(label_parts) = self.resolve_label_filter(&label).await? else {
            return Ok((Vec::new(), 0));
        };
        let order_sql = match order {
            SortOrder::Desc => "desc",
            SortOrder::Asc => "asc",
        };
        // For stats sorts use INNER JOIN so nulls never appear in the sort column.
        // For created/size (default) use LEFT JOIN so all files are returned.
        let (join_sql, sort_col) = match sort {
            FileStatSort::Created | FileStatSort::Size => ("left join file_stats fs on fs.file = u.id", if matches!(sort, FileStatSort::Size) { "u.size" } else { "u.created" }),
            FileStatSort::EgressBytes => (
                "inner join file_stats fs on fs.file = u.id",
                "fs.egress_bytes",
            ),
            FileStatSort::DownloadCount => (
                "inner join file_stats fs on fs.file = u.id",
                "(fs.egress_bytes / u.size)",
            ),
            FileStatSort::LastAccessed => (
                "inner join file_stats fs on fs.file = u.id",
                "fs.last_accessed",
            ),
        };

        let mut q = QueryBuilder::new(
            "select u.*, coalesce(fs.last_accessed, null) as last_accessed, \
             cast(coalesce(fs.egress_bytes, 0) as unsigned) as egress_bytes \
             from uploads u ",
        );
        q.push(join_sql);
        q.push(" where u.banned = false ");
        Self::build_all_files_where(&mut q, &mime_type, &label_parts);
        q.push(format!("order by {} {} limit ", sort_col, order_sql));
        q.push_bind(limit);
        q.push(" offset ");
        q.push_bind(offset);
        #[cfg_attr(not(feature = "labels"), allow(unused_mut))]
        let mut rows: Vec<FileUploadWithStats> = q.build_query_as().fetch_all(&self.pool).await?;

        let mut cq = QueryBuilder::new("select count(u.id) from uploads u where u.banned = false ");
        Self::build_all_files_where(&mut cq, &mime_type, &label_parts);
        let count: i64 = cq.build().fetch_one(&self.pool).await?.try_get(0)?;

        #[cfg(feature = "labels")]
        {
            let mut uploads: Vec<FileUpload> = rows.iter().map(|r| r.upload.clone()).collect();
            self.populate_labels_vec(&mut uploads).await?;
            for (row, upload) in rows.iter_mut().zip(uploads) {
                row.upload.labels = upload.labels;
            }
        }

        let file_ids: Vec<&[u8]> = rows.iter().map(|r| r.upload.id.as_slice()).collect();
        let owners_map = self.get_file_owners_batch(&file_ids).await?;

        let res = rows
            .into_iter()
            .map(|row| {
                let owners = owners_map
                    .get(row.upload.id.as_slice())
                    .cloned()
                    .unwrap_or_default();
                (row.upload, row.stats, owners)
            })
            .collect();
        Ok((res, count))
    }

    // ── Database-backed whitelist queries ──────────────────────────────────

    /// Return all entries in the database whitelist.
    pub async fn list_whitelist_entries(&self) -> Result<Vec<WhitelistEntry>, Error> {
        self.whitelist_list().await
    }

    /// List files whose `review_state` is not `None` and not `Reviewed`,
    /// ordered oldest-first so the backlog drains naturally.
    pub async fn list_files_pending_review(
        &self,
        offset: u32,
        limit: u32,
    ) -> Result<(Vec<(FileUpload, Vec<User>)>, i64), Error> {
        let results: Vec<FileUpload> = sqlx::query_as(
            "select * from uploads \
             where banned = false and review_state != 0 and review_state != 3 \
             order by created asc limit ? offset ?",
        )
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;

        let count: i64 = sqlx::query(
            "select count(id) from uploads \
             where banned = false and review_state != 0 and review_state != 3",
        )
        .fetch_one(&self.pool)
        .await?
        .try_get(0)?;

        #[allow(unused_mut)]
        let mut results = results;
        #[cfg(feature = "labels")]
        self.populate_labels_vec(&mut results).await?;

        let file_ids: Vec<&[u8]> = results.iter().map(|f| f.id.as_slice()).collect();
        let owners_map = self.get_file_owners_batch(&file_ids).await?;

        let res: Vec<(FileUpload, Vec<User>)> = results
            .into_iter()
            .map(|upload| {
                let owners = owners_map
                    .get(upload.id.as_slice())
                    .cloned()
                    .unwrap_or_default();
                (upload, owners)
            })
            .collect();
        Ok((res, count))
    }
}

// ── Whitelist admin handlers ────────────────────────────────────────────────

/// GET /admin/whitelist — list all DB whitelist entries
async fn admin_list_whitelist(
    auth: Nip98Auth,
    AxumState(state): AxumState<Arc<AppState>>,
) -> AdminResponse<Vec<WhitelistEntry>> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    match state.db.whitelist_list().await {
        Ok(entries) => AdminResponse::success(entries),
        Err(e) => AdminResponse::error(&format!("Failed to list whitelist: {}", e)),
    }
}

/// Request body for adding/removing a pubkey from the whitelist.
#[derive(Deserialize)]
struct WhitelistPubkeyBody {
    pubkey: String,
}

/// POST /admin/whitelist — add a pubkey to the DB whitelist
async fn admin_add_whitelist(
    auth: Nip98Auth,
    AxumState(state): AxumState<Arc<AppState>>,
    Json(body): Json<WhitelistPubkeyBody>,
) -> AdminResponse<()> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    // Validate: must be a 64-char hex string (32-byte pubkey)
    if body.pubkey.len() != 64 || hex::decode(&body.pubkey).is_err() {
        return AdminResponse::error("Invalid pubkey: must be a 64-character hex string");
    }

    match state.db.whitelist_add(&body.pubkey).await {
        Ok(()) => AdminResponse::success(()),
        Err(e) => AdminResponse::error(&format!("Failed to add to whitelist: {}", e)),
    }
}

/// DELETE /admin/whitelist — remove a pubkey from the DB whitelist
async fn admin_remove_whitelist(
    auth: Nip98Auth,
    AxumState(state): AxumState<Arc<AppState>>,
    Json(body): Json<WhitelistPubkeyBody>,
) -> AdminResponse<()> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    match state.db.whitelist_remove(&body.pubkey).await {
        Ok(()) => AdminResponse::success(()),
        Err(e) => AdminResponse::error(&format!("Failed to remove from whitelist: {}", e)),
    }
}

// ── Dynamic config endpoints ─────────────────────────────────────────────────

/// A single key/value config entry returned by the list endpoint.
#[derive(Serialize)]
struct ConfigEntry {
    pub key: String,
    pub value: String,
}

/// `PUT /admin/config/{key}` body.
#[derive(Deserialize)]
struct SetConfigBody {
    pub value: String,
}

/// `GET /admin/config` — list all database config overrides.
async fn admin_list_config(
    auth: Nip98Auth,
    AxumState(state): AxumState<Arc<AppState>>,
) -> AdminResponse<Vec<ConfigEntry>> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    match state.db.config_list().await {
        Ok(entries) => AdminResponse::success(
            entries
                .into_iter()
                .map(|(key, value)| ConfigEntry { key, value })
                .collect(),
        ),
        Err(e) => AdminResponse::error(&format!("Failed to list config: {}", e)),
    }
}

/// `PUT /admin/config/{key}` — set (upsert) a single config key.
///
/// The change is persisted to the database and the in-memory settings are
/// reloaded by the background watcher within [`DB_POLL_INTERVAL`] seconds (or
/// immediately on the next file-system event).
async fn admin_set_config(
    auth: Nip98Auth,
    Path(key): Path<String>,
    AxumState(state): AxumState<Arc<AppState>>,
    Json(body): Json<SetConfigBody>,
) -> AdminResponse<()> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    match state.db.config_set(&key, &body.value).await {
        Ok(()) => {
            state.reload_config().await;
            AdminResponse::success(())
        }
        Err(e) => AdminResponse::error(&format!("Failed to set config key '{}': {}", key, e)),
    }
}

/// `DELETE /admin/config/{key}` — remove a config override, reverting to the
/// static file value on the next reload.
async fn admin_delete_config(
    auth: Nip98Auth,
    Path(key): Path<String>,
    AxumState(state): AxumState<Arc<AppState>>,
) -> AdminResponse<()> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    match state.db.config_delete(&key).await {
        Ok(()) => {
            state.reload_config().await;
            AdminResponse::success(())
        }
        Err(e) => AdminResponse::error(&format!("Failed to delete config key '{}': {}", key, e)),
    }
}

/// Request body for adding a new label model.
#[cfg(feature = "labels")]
#[derive(Deserialize)]
struct AddLabelModelBody {
    /// Human-readable model name (e.g., "vit224", "nsfw-detector")
    name: String,
    /// Model type: "vit" or "generic_llm"
    model_type: String,
    /// HuggingFace repo ID (for vit type)
    hf_repo: Option<String>,
    /// API URL (for generic_llm type)
    api_url: Option<String>,
    /// Model name for API (for generic_llm type)
    llm_model: Option<String>,
    /// API key (optional, for generic_llm type)
    api_key: Option<String>,
    /// Custom prompt (optional, for generic_llm type)
    prompt: Option<String>,
    #[serde(default)]
    head_path: Option<String>,
    #[serde(default)]
    backbone: Option<String>,
    /// Labels to exclude (comma-separated)
    label_exclude: Option<String>,
    /// Minimum confidence threshold (optional)
    #[serde(default, deserialize_with = "deserialize_empty_string_as_none")]
    min_confidence: Option<f32>,
}

/// `GET /admin/label-models` — list all configured label models.
#[cfg(feature = "labels")]
async fn admin_list_label_models(
    auth: Nip98Auth,
    AxumState(state): AxumState<Arc<AppState>>,
) -> AdminResponse<Vec<LabelModel>> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    match state.db.get_label_models().await {
        Ok(models) => AdminResponse::success(models),
        Err(e) => AdminResponse::error(&format!("Failed to list label models: {}", e)),
    }
}

/// `POST /admin/label-models` — add a new label model.
#[cfg(feature = "labels")]
async fn admin_add_label_model(
    auth: Nip98Auth,
    AxumState(state): AxumState<Arc<AppState>>,
    Json(body): Json<AddLabelModelBody>,
) -> AdminResponse<()> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    // Normalize and validate the model name
    let name = body.name.trim().to_string();
    if name.is_empty() {
        return AdminResponse::error("Model name cannot be empty or whitespace");
    }

    // Build the config JSON based on model type
    let model_config = match body.model_type.as_str() {
        "vit" => {
            let hf_repo = match body.hf_repo {
                Some(repo) => repo,
                None => {
                    return AdminResponse::error("ViT model requires hf_repo field");
                }
            };
            if hf_repo.is_empty() {
                return AdminResponse::error("ViT model requires non-empty hf_repo field");
            }
            serde_json::json!({
                "name": name.clone(),
                "type": "vit",
                "hf_repo": hf_repo,
            })
        }
        "generic_llm" => {
            let api_url = match body.api_url {
                Some(url) => url,
                None => {
                    return AdminResponse::error("Generic LLM model requires api_url field");
                }
            };
            if api_url.is_empty() {
                return AdminResponse::error("Generic LLM model requires non-empty api_url field");
            }
            let llm_model = match body.llm_model {
                Some(model) => model,
                None => {
                    return AdminResponse::error("Generic LLM model requires llm_model field");
                }
            };
            if llm_model.is_empty() {
                return AdminResponse::error(
                    "Generic LLM model requires non-empty llm_model field",
                );
            }
            let mut config = serde_json::json!({
                "name": name.clone(),
                "type": "generic_llm",
                "api_url": api_url,
                "model": llm_model,
            });
            if let Some(key) = body.api_key {
                config["api_key"] = serde_json::json!(key);
            }
            if let Some(prompt) = body.prompt {
                config["prompt"] = serde_json::json!(prompt);
            }
            config
        }
        "taxonomy" => {
            let pick = |v: Option<String>| v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
            let head_path = pick(body.head_path);
            let hf_repo = pick(body.hf_repo);
            if head_path.is_none() && hf_repo.is_none() {
                return AdminResponse::error("Taxonomy model requires head_path or hf_repo");
            }
            let mut config = serde_json::json!({
                "name": name.clone(),
                "type": "taxonomy",
            });
            if let Some(p) = head_path {
                config["head_path"] = serde_json::json!(p);
            }
            if let Some(r) = hf_repo {
                config["hf_repo"] = serde_json::json!(r);
            }
            if let Some(b) = pick(body.backbone) {
                config["backbone"] = serde_json::json!(b);
            }
            config
        }
        _ => {
            return AdminResponse::error(
                "Invalid model_type. Use 'vit', 'generic_llm' or 'taxonomy'",
            );
        }
    };

    // Add optional fields
    let mut model_config = model_config;
    if let Some(exclude) = body.label_exclude {
        model_config["label_exclude"] = serde_json::json!(
            exclude
                .split(',')
                .map(|s| s.trim().to_string())
                .collect::<Vec<_>>()
        );
    }
    if let Some(confidence) = body.min_confidence {
        model_config["min_confidence"] = serde_json::json!(confidence);
    }

    let config_str = match serde_json::to_string(&model_config) {
        Ok(s) => s,
        Err(e) => {
            return AdminResponse::error(&format!(
                "Failed to serialize label model configuration: {}",
                e
            ));
        }
    };

    match state
        .db
        .add_label_model(&name, &body.model_type, &config_str)
        .await
    {
        Ok(()) => {
            log::info!("Added label model: {}", name);
            state.reload_config().await;
            AdminResponse::success(())
        }
        Err(e) => AdminResponse::error(&format!("Failed to add label model: {}", e)),
    }
}

/// `DELETE /admin/label-models/{name}` — remove a label model.
#[cfg(feature = "labels")]
async fn admin_remove_label_model(
    auth: Nip98Auth,
    Path(name): Path<String>,
    AxumState(state): AxumState<Arc<AppState>>,
) -> AdminResponse<()> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    match state.db.remove_label_model(&name).await {
        Ok(()) => {
            log::info!("Removed label model: {}", name);
            state.reload_config().await;
            AdminResponse::success(())
        }
        Err(e) => AdminResponse::error(&format!("Failed to remove label model: {}", e)),
    }
}

/// `GET /admin/label-flag-terms` — get the current label flag terms.
#[cfg(feature = "labels")]
async fn admin_get_label_flag_terms(
    auth: Nip98Auth,
    AxumState(state): AxumState<Arc<AppState>>,
) -> AdminResponse<serde_json::Value> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    let settings = state.settings().await;
    let flag_terms = settings
        .label_flag_terms
        .map(|terms| serde_json::to_value(terms).unwrap_or(serde_json::Value::Null))
        .unwrap_or(serde_json::Value::Null);

    AdminResponse::success(flag_terms)
}

/// `PUT /admin/label-flag-terms` body.
#[cfg(feature = "labels")]
#[derive(serde::Deserialize)]
struct SetLabelFlagTermsBody {
    terms: Vec<String>,
}

/// `PUT /admin/label-flag-terms` — set the label flag terms.
#[cfg(feature = "labels")]
async fn admin_set_label_flag_terms(
    auth: Nip98Auth,
    AxumState(state): AxumState<Arc<AppState>>,
    Json(body): Json<SetLabelFlagTermsBody>,
) -> AdminResponse<()> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    // Validate terms
    if body.terms.is_empty() {
        return AdminResponse::error("Terms list cannot be empty");
    }

    // Store as JSON in config table
    let terms_json = match serde_json::to_string(&body.terms) {
        Ok(json) => json,
        Err(e) => return AdminResponse::error(&format!("Failed to serialize terms: {}", e)),
    };

    match state.db.config_set("label_flag_terms", &terms_json).await {
        Ok(()) => {
            log::info!("Updated label flag terms: {} terms", body.terms.len());
            state.reload_config().await;
            AdminResponse::success(())
        }
        Err(e) => AdminResponse::error(&format!("Failed to save label flag terms: {}", e)),
    }
}

/// `DELETE /admin/label-flag-terms` — delete the label flag terms (revert to default).
#[cfg(feature = "labels")]
async fn admin_delete_label_flag_terms(
    auth: Nip98Auth,
    AxumState(state): AxumState<Arc<AppState>>,
) -> AdminResponse<()> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    match state.db.config_delete("label_flag_terms").await {
        Ok(()) => {
            log::info!("Deleted label flag terms");
            state.reload_config().await;
            AdminResponse::success(())
        }
        Err(e) => AdminResponse::error(&format!("Failed to delete label flag terms: {}", e)),
    }
}

pub(crate) fn cleanup_rules(
    settings: &crate::settings::Settings,
    label_files_deleted: Option<u64>,
) -> Vec<RuleInfo> {
    #[cfg_attr(not(feature = "labels"), allow(unused_mut))]
    let mut rules = describe(&default_heuristics(), settings);
    #[cfg(feature = "labels")]
    {
        let config = label_delete_config(settings);
        let terms = settings.label_delete_terms.clone().unwrap_or_default();
        rules.push(RuleInfo {
            name: "label".to_string(),
            description:
                "Deletes files when the labeler applies a label matching a delete term. Dry run only records matches."
                    .to_string(),
            enabled: terms.iter().any(|t| !t.trim().is_empty()),
            settings: vec![
                RuleSetting::new("label_delete_terms", config["terms"].clone()),
                RuleSetting::new(
                    "label_delete_min_confidence",
                    config["min_confidence"].clone(),
                ),
                RuleSetting::new("label_delete_dry_run", config["dry_run"].clone()),
            ],
            files_deleted: label_files_deleted,
        });
    }
    #[cfg(not(feature = "labels"))]
    let _ = label_files_deleted;
    rules
}

/// `GET /admin/cleanup/rules` - list every file deletion rule with its live settings.
async fn admin_cleanup_rules(
    auth: Nip98Auth,
    AxumState(state): AxumState<Arc<AppState>>,
) -> AdminResponse<Vec<RuleInfo>> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }
    let settings = state.settings().await;
    #[cfg(feature = "labels")]
    let label_deleted = state.db.count_label_deletions().await.ok();
    #[cfg(not(feature = "labels"))]
    let label_deleted = None;
    AdminResponse::success(cleanup_rules(&settings, label_deleted))
}

/// `GET /admin/label-delete-terms` — get the label delete terms.
#[cfg(feature = "labels")]
async fn admin_get_label_delete_terms(
    auth: Nip98Auth,
    AxumState(state): AxumState<Arc<AppState>>,
) -> AdminResponse<serde_json::Value> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    let settings = state.settings().await;
    AdminResponse::success(label_delete_config(&settings))
}

#[cfg(feature = "labels")]
fn label_delete_config(settings: &crate::settings::Settings) -> serde_json::Value {
    serde_json::json!({
        "terms": settings.label_delete_terms.clone().unwrap_or_default(),
        "min_confidence": (settings.label_delete_min_confidence.unwrap_or(0.8) as f64 * 1e4).round() / 1e4,
        "dry_run": settings.label_delete_dry_run.unwrap_or(true),
    })
}

/// `PUT /admin/label-delete-terms` — set the label delete terms.
#[cfg(feature = "labels")]
async fn admin_set_label_delete_terms(
    auth: Nip98Auth,
    AxumState(state): AxumState<Arc<AppState>>,
    Json(body): Json<SetLabelFlagTermsBody>,
) -> AdminResponse<()> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    if body.terms.is_empty() || body.terms.iter().any(|t| t.trim().is_empty()) {
        return AdminResponse::error("Terms must be a non-empty list of non-empty strings");
    }

    let terms_json = match serde_json::to_string(&body.terms) {
        Ok(json) => json,
        Err(e) => return AdminResponse::error(&format!("Failed to serialize terms: {}", e)),
    };

    match state
        .db
        .config_set("label_delete_terms", &terms_json)
        .await
    {
        Ok(()) => {
            log::info!("Updated label delete terms: {} terms", body.terms.len());
            state.reload_config().await;
            AdminResponse::success(())
        }
        Err(e) => AdminResponse::error(&format!("Failed to save label delete terms: {}", e)),
    }
}

/// `DELETE /admin/label-delete-terms` — clear the label delete terms.
#[cfg(feature = "labels")]
async fn admin_delete_label_delete_terms(
    auth: Nip98Auth,
    AxumState(state): AxumState<Arc<AppState>>,
) -> AdminResponse<()> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    match state.db.config_delete("label_delete_terms").await {
        Ok(()) => {
            log::info!("Deleted label delete terms");
            state.reload_config().await;
            AdminResponse::success(())
        }
        Err(e) => AdminResponse::error(&format!("Failed to delete label delete terms: {}", e)),
    }
}

#[cfg(feature = "labels")]
#[derive(Deserialize)]
struct LabelDeletionsQuery {
    dry_run: Option<bool>,
    offset: Option<u32>,
    limit: Option<u32>,
}

/// `GET /admin/label-deletions` — audit of automatic label deletions.
/// `?dry_run=true` lists the files that would be deleted, `?dry_run=false` the real deletions.
#[cfg(feature = "labels")]
async fn admin_list_label_deletions(
    auth: Nip98Auth,
    AxumState(state): AxumState<Arc<AppState>>,
    Query(q): Query<LabelDeletionsQuery>,
) -> AdminResponse<Vec<crate::db::LabelDeletion>> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }

    match state
        .db
        .list_label_deletions(
            q.dry_run,
            q.offset.unwrap_or(0),
            q.limit.unwrap_or(50).min(500),
        )
        .await
    {
        Ok(rows) => AdminResponse::success(rows),
        Err(e) => AdminResponse::error(&format!("Failed to list label deletions: {}", e)),
    }
}

#[cfg(feature = "labels")]
#[derive(Deserialize)]
struct LabelPurgeBody {
    term: String,
}

#[cfg(feature = "labels")]
#[derive(Deserialize)]
struct LabelPurgeQuery {
    term: String,
}

/// `GET /admin/label-deletions/purge?term=x` — count files a purge of `term` would delete.
#[cfg(feature = "labels")]
async fn admin_count_label_purge(
    auth: Nip98Auth,
    AxumState(state): AxumState<Arc<AppState>>,
    Query(q): Query<LabelPurgeQuery>,
) -> AdminResponse<usize> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }
    if q.term.trim().is_empty() {
        return AdminResponse::error("Term cannot be empty");
    }
    let models = state.settings().await.label_models.unwrap_or_default();
    let (term, scope) = crate::background::label_files::purge_scope(&q.term, &models);
    match state.db.files_with_label_matching(&term, &scope).await {
        Ok(files) => AdminResponse::success(files.len()),
        Err(e) => AdminResponse::error(&format!("Failed to count matching files: {}", e)),
    }
}

/// `POST /admin/label-deletions/purge` — delete every existing file with a label matching `term`.
#[cfg(feature = "labels")]
async fn admin_purge_label(
    auth: Nip98Auth,
    AxumState(state): AxumState<Arc<AppState>>,
    Json(body): Json<LabelPurgeBody>,
) -> AdminResponse<usize> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }
    let term = body.term.trim().to_string();
    if term.is_empty() {
        return AdminResponse::error("Term cannot be empty");
    }
    let models = state.settings().await.label_models.unwrap_or_default();
    let (match_term, scope) = crate::background::label_files::purge_scope(&term, &models);
    let files = match state.db.files_with_label_matching(&match_term, &scope).await {
        Ok(f) => f,
        Err(e) => return AdminResponse::error(&format!("Failed to find matching files: {}", e)),
    };
    let count = files.len();
    log::warn!("Admin purge of label '{}': deleting {} files", term, count);
    let db = state.db.clone();
    let fs = state.fs.clone();
    tokio::spawn(async move {
        for (id, label, model) in files {
            let hit = crate::background::label_files::DeleteMatch {
                term: term.clone(),
                label,
                confidence: 1.0,
                reason: Some(format!("label:{} (admin purge)", term)),
            };
            crate::background::label_files::LabelFiles::auto_delete(
                &db, &fs, &id, &model, &hit, false,
            )
            .await;
        }
        log::warn!("Admin purge of label '{}' finished", term);
    });
    AdminResponse::success(count)
}

#[cfg(feature = "labels")]
#[derive(Deserialize)]
struct LabelSweepQuery {
    dry_run: Option<bool>,
}

#[cfg(feature = "labels")]
#[derive(Serialize)]
struct LabelSweepFile {
    file: String,
    term: String,
    label: String,
    unknown_confidence: bool,
}

#[cfg(feature = "labels")]
#[derive(Serialize)]
struct LabelSweepResult {
    dry_run: bool,
    count: usize,
    files: Vec<LabelSweepFile>,
}

#[cfg(feature = "labels")]
pub(crate) const SWEEP_LISTED_FILES_MAX: usize = 500;

#[cfg(feature = "labels")]
async fn admin_sweep_label_deletions(
    auth: Nip98Auth,
    AxumState(state): AxumState<Arc<AppState>>,
    Query(q): Query<LabelSweepQuery>,
) -> AdminResponse<LabelSweepResult> {
    if let Err(e) = require_admin(&auth, &state.db).await {
        return AdminResponse::error(&e);
    }
    let dry_run = q.dry_run.unwrap_or(true);
    let policy =
        crate::background::label_files::DeletePolicy::from_settings(&state.settings().await);
    match crate::background::label_files::sweep_and_delete(&state.db, &state.fs, &policy, !dry_run)
        .await
    {
        Ok(hits) => {
            let count = hits.len();
            let files: Vec<LabelSweepFile> = hits
                .iter()
                .take(SWEEP_LISTED_FILES_MAX)
                .map(|h| LabelSweepFile {
                    file: hex::encode(&h.file),
                    term: h.term().to_string(),
                    label: h.label().to_string(),
                    unknown_confidence: h.unknown_confidence(),
                })
                .collect();
            log::warn!(
                "Label delete sweep (dry_run={}): {} files matched",
                dry_run,
                count
            );
            AdminResponse::success(LabelSweepResult {
                dry_run,
                count,
                files,
            })
        }
        Err(e) => AdminResponse::error(&format!("Failed to sweep stored labels: {}", e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{FileUpload, ReviewState};
    use crate::file_stats::FileStats;
    use crate::routes::Nip94Event;
    use crate::settings::Settings;
    use chrono::DateTime;

    fn make_upload(id_byte: u8, mime: &str) -> FileUpload {
        FileUpload {
            id: vec![id_byte; 32],
            name: Some("test.png".to_string()),
            size: 1024,
            mime_type: mime.to_string(),
            created: DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            width: Some(800),
            height: Some(600),
            blur_hash: Some("LEHV6nWB2yk8pyo0adR*.7kCMdnj".to_string()),
            alt: None,
            duration: None,
            bitrate: None,
            review_state: ReviewState::None,
            banned: false,
            #[cfg(feature = "labels")]
            labels: vec![],
            #[cfg(feature = "media-compression")]
            phash: None,
        }
    }

    fn make_stats(egress: u64) -> FileStats {
        FileStats {
            last_accessed: Some(DateTime::from_timestamp(1_700_001_000, 0).unwrap()),
            egress_bytes: egress,
        }
    }

    #[cfg(feature = "labels")]
    #[test]
    fn label_delete_config_reports_defaults_and_overrides() {
        let defaults = label_delete_config(&default_settings());
        assert_eq!(
            defaults,
            serde_json::json!({"terms": [], "min_confidence": 0.8, "dry_run": true})
        );

        let mut s = default_settings();
        s.label_delete_terms = Some(vec!["gore".to_string()]);
        s.label_delete_min_confidence = Some(0.5);
        s.label_delete_dry_run = Some(false);
        let v = label_delete_config(&s);
        assert_eq!(v["terms"], serde_json::json!(["gore"]));
        assert_eq!(v["min_confidence"], serde_json::json!(0.5));
        assert_eq!(v["dry_run"], serde_json::json!(false));
    }

    #[test]
    fn cleanup_rules_lists_every_rule_with_enabled_state() {
        #[cfg_attr(not(feature = "labels"), allow(unused_mut))]
        let mut s = default_settings();
        let names = |r: &[RuleInfo]| r.iter().map(|r| r.name.clone()).collect::<Vec<_>>();
        let rules = cleanup_rules(&s, None);
        #[cfg_attr(not(feature = "labels"), allow(unused_mut))]
        let mut expected = vec!["inactive", "expired", "zero_egress", "few_upload_non_media"];
        #[cfg(feature = "labels")]
        expected.push("label");
        assert_eq!(names(&rules), expected);
        assert!(rules.iter().all(|r| !r.enabled));
        assert!(rules.iter().all(|r| !r.description.is_empty()));
        assert!(rules.iter().all(|r| !r.settings.is_empty()));

        s.delete_after_days = Some(30);
        s.delete_few_upload_max_files = Some(3);
        let rules = cleanup_rules(&s, None);
        let enabled: Vec<_> = rules
            .iter()
            .filter(|r| r.enabled)
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(enabled, vec!["expired", "few_upload_non_media"]);
        let few = rules
            .iter()
            .find(|r| r.name == "few_upload_non_media")
            .unwrap();
        assert_eq!(few.settings[0].key, "delete_few_upload_max_files");
        assert_eq!(few.settings[0].value, serde_json::json!(3));
        assert_eq!(few.settings[1].value, serde_json::json!(24));
    }

    #[cfg(feature = "labels")]
    #[test]
    fn cleanup_rules_label_rule_follows_terms_and_reports_count() {
        let mut s = default_settings();
        s.label_delete_terms = Some(vec!["gore".to_string()]);
        s.label_delete_dry_run = Some(false);
        let rules = cleanup_rules(&s, Some(7));
        let label = rules.iter().find(|r| r.name == "label").unwrap();
        assert!(label.enabled);
        assert_eq!(label.files_deleted, Some(7));
        let dry = label
            .settings
            .iter()
            .find(|x| x.key == "label_delete_dry_run")
            .unwrap();
        assert_eq!(dry.value, serde_json::json!(false));
    }

    #[cfg(feature = "labels")]
    #[tokio::test]
    async fn label_sweep_endpoint_requires_admin_auth() {
        use crate::file_stats::FileStatsTracker;
        use crate::filesystem::FileStore;
        use crate::whitelist::Whitelist;
        use tokio::sync::RwLock;
        use tower::ServiceExt;

        let settings = Arc::new(RwLock::new(default_settings()));
        let pool = sqlx::mysql::MySqlPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(50))
            .connect_lazy("mysql://user:pass@127.0.0.1:1/route96")
            .unwrap();
        let state = Arc::new(AppState {
            fs: FileStore::new(settings.clone()),
            db: Database::from_pool(pool),
            config_path: String::new(),
            settings,
            wl: Arc::new(RwLock::new(Whitelist::default())),
            file_stats: FileStatsTracker::new(),
            #[cfg(feature = "payments")]
            lnd: None,
        });
        let response = admin_routes()
            .with_state(state)
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/admin/label-deletions/sweep")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[cfg(feature = "labels")]
    #[tokio::test]
    #[ignore = "needs ROUTE96_TEST_DATABASE"]
    async fn label_sweep_rejects_non_admin_and_lists_for_admin() {
        use crate::file_stats::FileStatsTracker;
        use crate::filesystem::FileStore;
        use crate::whitelist::Whitelist;
        use nostr::{EventBuilder, Keys, Kind};
        use sqlx::Executor;
        use tokio::sync::RwLock;

        let url = std::env::var("ROUTE96_TEST_DATABASE").expect("set ROUTE96_TEST_DATABASE");
        let name = format!("r96_sweep_{}", uuid::Uuid::new_v4().simple());
        let root = Database::new(&url).await.unwrap();
        root.pool
            .execute(format!("create database {}", name).as_str())
            .await
            .unwrap();
        let db = Database::new(&format!("{}/{}", url, name)).await.unwrap();
        db.migrate().await.unwrap();

        let mut s = default_settings();
        s.label_delete_terms = Some(vec!["child+nsfw".to_string()]);
        let settings = Arc::new(RwLock::new(s));
        let state = Arc::new(AppState {
            fs: FileStore::new(settings.clone()),
            db: db.clone(),
            config_path: String::new(),
            settings,
            wl: Arc::new(RwLock::new(Whitelist::default())),
            file_stats: FileStatsTracker::new(),
            #[cfg(feature = "payments")]
            lnd: None,
        });

        let id = vec![5u8; 32];
        db.add_file(
            &FileUpload {
                id: id.clone(),
                size: 1,
                mime_type: "image/png".to_string(),
                created: chrono::Utc::now(),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        for (l, m, c) in [("nsfw", "nsfw", 0.9999), ("child", "qwen3.5", 0.92)] {
            db.add_file_label(
                &id,
                &crate::db::FileLabel::scored(l.to_string(), m.to_string(), c),
            )
            .await
            .unwrap();
        }

        let auth_for = |keys: &Keys| Nip98Auth {
            content_type: None,
            content_length: None,
            event: EventBuilder::new(Kind::HttpAuth, "")
                .sign_with_keys(keys)
                .unwrap(),
        };
        let user = Keys::generate();
        db.upsert_user(&user.public_key().to_bytes().to_vec())
            .await
            .unwrap();
        let denied = admin_sweep_label_deletions(
            auth_for(&user),
            AxumState(state.clone()),
            Query(LabelSweepQuery { dry_run: None }),
        )
        .await;
        assert!(matches!(denied, AdminResponse::GenericError(_)));

        let admin = Keys::generate();
        let admin_pk = admin.public_key().to_bytes().to_vec();
        db.upsert_user(&admin_pk).await.unwrap();
        sqlx::query("update users set is_admin = 1 where pubkey = ?")
            .bind(&admin_pk)
            .execute(&db.pool)
            .await
            .unwrap();
        let ok = admin_sweep_label_deletions(
            auth_for(&admin),
            AxumState(state.clone()),
            Query(LabelSweepQuery { dry_run: None }),
        )
        .await;
        let AdminResponse::Ok(Json(base)) = ok else {
            panic!("admin sweep failed");
        };
        let data = base.data.unwrap();
        assert_eq!(data.count, 1);
        assert_eq!(data.files.len(), 1);
        assert!(data.dry_run);
        assert!(
            db.list_label_deletions(None, 0, 10)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn cleanup_rules_endpoint_requires_admin_auth() {
        use crate::file_stats::FileStatsTracker;
        use crate::filesystem::FileStore;
        use crate::whitelist::Whitelist;
        use tokio::sync::RwLock;
        use tower::ServiceExt;

        let settings = Arc::new(RwLock::new(default_settings()));
        let pool = sqlx::mysql::MySqlPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(50))
            .connect_lazy("mysql://user:pass@127.0.0.1:1/route96")
            .unwrap();
        let state = Arc::new(AppState {
            fs: FileStore::new(settings.clone()),
            db: Database::from_pool(pool),
            config_path: String::new(),
            settings,
            wl: Arc::new(RwLock::new(Whitelist::default())),
            file_stats: FileStatsTracker::new(),
            #[cfg(feature = "payments")]
            lnd: None,
        });
        let response = admin_routes()
            .with_state(state)
            .oneshot(
                axum::http::Request::builder()
                    .uri("/admin/cleanup/rules")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    fn default_settings() -> Settings {
        Settings {
            listen: None,
            storage_dir: "/tmp".to_string(),
            database: "mysql://localhost/test".to_string(),
            max_upload_bytes: 104_857_600,
            public_url: "https://example.com".to_string(),
            whitelist: None,
            webhook_url: None,
            #[cfg(feature = "labels")]
            models_dir: None,
            #[cfg(feature = "labels")]
            label_models: None,
            #[cfg(feature = "labels")]
            label_flag_terms: None,
            #[cfg(feature = "labels")]
            label_delete_terms: None,
            #[cfg(feature = "labels")]
            label_delete_min_confidence: None,
            #[cfg(feature = "labels")]
            label_delete_dry_run: None,
            reject_sensitive_exif: None,
            reject_steganography: None,
            steganography_scan_max_bytes: None,
            media_worker_timeout_secs: None,
            media_worker_memory_mb: None,
            #[cfg(feature = "media-compression")]
            identical_media_dedup: None,
            #[cfg(feature = "media-compression")]
            identical_media_dedup_distance: None,
            #[cfg(feature = "media-compression")]
            identical_media_dedup_allow_override: None,
            #[cfg(feature = "payments")]
            payments: None,
            #[cfg(feature = "payments")]
            payment_repair_days: None,
            delete_unaccessed_days: None,
            delete_after_days: None,
            delete_zero_egress_days: None,
            delete_few_upload_max_files: None,
            delete_few_upload_min_age_hours: None,
            cold_storage_dir: None,
            cold_storage_min_downloads: None,
            cold_storage_after_days: None,
        }
    }

    /// `UserFile` wraps `Nip94Event` + `FileStats`; confirm both are set.
    #[test]
    fn user_file_contains_nip94_and_stats() {
        let upload = make_upload(1, "image/png");
        let stats = make_stats(9999);
        let settings = default_settings();

        let user_file = UserFile {
            inner: Nip94Event::from_upload(&settings, &upload),
            stats: stats.clone(),
        };

        // The NIP-94 tags must include the url and sha256 hash.
        let url_tag = user_file
            .inner
            .tags
            .iter()
            .find(|t| t.first().map(|s| s.as_str()) == Some("url"));
        assert!(url_tag.is_some(), "url tag must be present");
        let url_val = &url_tag.unwrap()[1];
        assert!(
            url_val.starts_with("https://example.com/"),
            "url must use public_url"
        );

        let x_tag = user_file
            .inner
            .tags
            .iter()
            .find(|t| t.first().map(|s| s.as_str()) == Some("x"));
        assert!(x_tag.is_some(), "sha256 (x) tag must be present");

        // Stats should be carried through unchanged.
        assert_eq!(user_file.stats.egress_bytes, 9999);
        assert!(user_file.stats.last_accessed.is_some());
    }

    /// `UserFile` serialises to JSON without the `uploader` key.
    #[test]
    fn user_file_json_has_no_uploader_field() {
        let upload = make_upload(2, "image/jpeg");
        let settings = default_settings();

        let user_file = UserFile {
            inner: Nip94Event::from_upload(&settings, &upload),
            stats: make_stats(0),
        };

        let json = serde_json::to_value(&user_file).expect("serialisation must succeed");
        assert!(
            json.get("uploader").is_none(),
            "user file must not expose uploader"
        );
        // But it should have the stats object.
        let stats = json.get("stats").expect("stats must be present");
        assert!(
            stats.get("egress_bytes").is_some(),
            "egress_bytes must be present inside stats"
        );
    }

    /// Verify the mapping from `(FileUpload, FileStats)` to `UserFile` used in the handler.
    #[test]
    fn user_file_mapping_preserves_all_fields() {
        let settings = default_settings();
        let pairs: Vec<(FileUpload, FileStats)> = vec![
            (make_upload(3, "image/gif"), make_stats(100)),
            (make_upload(4, "video/mp4"), make_stats(200)),
        ];

        let user_files: Vec<UserFile> = pairs
            .into_iter()
            .map(|(upload, stats)| UserFile {
                inner: Nip94Event::from_upload(&settings, &upload),
                stats,
            })
            .collect();

        assert_eq!(user_files.len(), 2);
        assert_eq!(user_files[0].stats.egress_bytes, 100);
        assert_eq!(user_files[1].stats.egress_bytes, 200);
    }

    /// `UserListFilesQuery` default values: page=0, count=50, sort=created, order=desc.
    #[test]
    fn user_list_files_query_defaults() {
        let q: UserListFilesQuery =
            serde_json::from_str("{}").expect("empty object must deserialise with defaults");
        assert_eq!(q.page, 0);
        assert_eq!(q.count, 50);
        assert!(matches!(q.sort, FileStatSort::Created));
        assert!(matches!(q.order, SortOrder::Desc));
        assert!(q.mime_type.is_none());
        assert!(q.label.is_none());
    }

    /// `UserListFilesQuery` accepts all sort/order/filter variants.
    #[test]
    fn user_list_files_query_sort_and_filter_params() {
        let q: UserListFilesQuery = serde_json::from_str(
            r#"{"sort":"egress_bytes","order":"asc","mime_type":"image/","label":"nsfw"}"#,
        )
        .expect("must deserialise");
        assert!(matches!(q.sort, FileStatSort::EgressBytes));
        assert!(matches!(q.order, SortOrder::Asc));
        assert_eq!(q.mime_type.as_deref(), Some("image/"));
        assert_eq!(q.label.as_deref(), Some("nsfw"));

        let q2: UserListFilesQuery =
            serde_json::from_str(r#"{"sort":"last_accessed","order":"desc"}"#)
                .expect("must deserialise");
        assert!(matches!(q2.sort, FileStatSort::LastAccessed));
        assert!(matches!(q2.order, SortOrder::Desc));
    }
}
