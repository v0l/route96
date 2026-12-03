use crate::file_stats::{FileStatSnapshot, FileStats};
use crate::filesystem::NewFileResult;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use sqlx::migrate::MigrateError;
use sqlx::{Error, Executor, FromRow, QueryBuilder, Row};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Column to sort files by.
#[derive(Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FileStatSort {
    /// Sort by upload creation time (default).
    #[default]
    Created,
    /// Sort by file size in bytes.
    Size,
    /// Sort by cumulative egress bytes.
    EgressBytes,
    /// Sort by egress bytes (user-facing label: downloads).
    DownloadCount,
    LastAccessed,
}

/// Sort direction.
#[derive(Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SortOrder {
    #[default]
    Desc,
    Asc,
}

#[derive(Deserialize, Default, Clone, Copy, Debug)]
#[serde(rename_all = "snake_case")]
pub enum UserSort {
    #[default]
    Created,
    Size,
    Uploads,
    Egress,
    Ratio,
    LastUpload,
}

#[derive(Clone, Debug, FromRow, Serialize)]
pub struct UserSummary {
    #[serde(with = "hex")]
    pub pubkey: Vec<u8>,
    pub created: DateTime<Utc>,
    pub is_admin: bool,
    pub banned: bool,
    pub paid_until: Option<DateTime<Utc>>,
    pub file_count: u64,
    pub total_size: u64,
    pub egress_bytes: u64,
    pub traffic_ratio: Option<f64>,
    pub last_upload: Option<DateTime<Utc>>,
}

/// Review/moderation state for an uploaded file.
///
/// Stored as a `TINYINT UNSIGNED` in MySQL (0–3).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[repr(u16)]
pub enum ReviewState {
    /// No review needed (default). Value = 0.
    #[default]
    None = 0,
    /// Auto-flagged because AI labels matched a configured term. Value = 1.
    LabelFlagged = 1,
    /// Flagged because a user submitted a report. Value = 2.
    Reported = 2,
    /// An admin has reviewed the file and cleared it. Value = 3.
    Reviewed = 3,
}

/// A [`FileUpload`] row joined with its [`FileStats`] row.
///
/// Used by queries that select `u.*, fs.last_accessed, fs.egress_bytes` in one
/// go so that `query_as` can deserialise both structs without manual field
/// extraction.
#[derive(Clone, FromRow)]
pub struct FileUploadWithStats {
    #[sqlx(flatten)]
    pub upload: FileUpload,
    #[sqlx(flatten)]
    pub stats: FileStats,
}

#[derive(Clone, Debug, FromRow)]
pub struct UploadDownloads {
    pub id: Vec<u8>,
    pub size: u64,
    pub created: DateTime<Utc>,
    pub egress_bytes: u64,
}

#[derive(Clone, FromRow, Default, Serialize)]
pub struct FileUpload {
    /// SHA-256 hash of the file
    #[serde(with = "hex")]
    pub id: Vec<u8>,
    /// Filename
    pub name: Option<String>,
    /// Size in bytes
    pub size: u64,
    /// MIME type
    pub mime_type: String,
    /// When the upload was created
    pub created: DateTime<Utc>,
    /// Width of the media in pixels
    pub width: Option<u32>,
    /// Height of the media in pixels
    pub height: Option<u32>,
    /// Blurhash of the media
    pub blur_hash: Option<String>,
    /// Alt text of the media
    pub alt: Option<String>,
    /// Duration of media in seconds
    pub duration: Option<f32>,
    /// Average bitrate in bits/s
    pub bitrate: Option<u32>,
    /// Moderation review state
    pub review_state: ReviewState,
    /// When true the file has been admin-deleted and re-uploads must be rejected.
    pub banned: bool,
    #[sqlx(skip)]
    #[cfg(feature = "labels")]
    pub labels: Vec<FileLabel>,
    #[sqlx(skip)]
    #[cfg(feature = "media-compression")]
    pub phash: Option<[u8; 8]>,
}

impl From<&NewFileResult> for FileUpload {
    fn from(value: &NewFileResult) -> Self {
        Self {
            id: value.id.clone(),
            name: None,
            size: value.size,
            mime_type: value.mime_type.clone(),
            created: Utc::now(),
            width: value.width,
            height: value.height,
            blur_hash: value.blur_hash.clone(),
            alt: None,
            duration: value.duration,
            bitrate: value.bitrate,
            review_state: ReviewState::None,
            banned: false,
            #[cfg(feature = "labels")]
            labels: value.labels.clone(),
            #[cfg(feature = "media-compression")]
            phash: value.phash,
        }
    }
}
#[derive(Clone, FromRow, Serialize)]
pub struct User {
    pub id: u64,
    #[serde(with = "hex")]
    pub pubkey: Vec<u8>,
    pub created: DateTime<Utc>,
    pub is_admin: bool,
    pub banned: bool,
    pub ban_reason: Option<String>,
    #[cfg(feature = "payments")]
    pub paid_until: Option<DateTime<Utc>>,
    #[cfg(feature = "payments")]
    pub paid_size: u64,
}

#[cfg(feature = "labels")]
#[derive(Clone, FromRow, Serialize)]
pub struct FileLabel {
    pub file: Vec<u8>,
    pub label: String,
    pub created: DateTime<Utc>,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
}

#[cfg(feature = "labels")]
impl FileLabel {
    pub fn new(label: String, model: String) -> Self {
        Self {
            file: vec![],
            label,
            created: Utc::now(),
            model,
            confidence: None,
        }
    }

    pub fn scored(label: String, model: String, confidence: f32) -> Self {
        Self {
            confidence: Some(confidence),
            ..Self::new(label, model)
        }
    }
}

#[cfg(feature = "labels")]
#[derive(Clone, Debug, PartialEq)]
pub enum LabelModelScope {
    Except(Vec<String>),
    Only(String),
}

#[cfg(feature = "labels")]
#[derive(Clone, FromRow, Serialize)]
pub struct LabelDeletion {
    #[serde(with = "hex")]
    pub file: Vec<u8>,
    pub pubkeys: String,
    pub term: String,
    pub label: String,
    pub model: String,
    pub confidence: f32,
    pub reason: String,
    pub dry_run: bool,
    #[sqlx(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<DateTime<Utc>>,
}

#[derive(Clone, FromRow, Serialize)]
pub struct UserStats {
    pub file_count: u64,
    pub total_size: u64,
}

#[cfg(feature = "payments")]
#[derive(Clone, FromRow, Serialize)]
pub struct Payment {
    pub payment_hash: Vec<u8>,
    pub user_id: u64,
    pub created: DateTime<Utc>,
    pub amount: u64,
    pub is_paid: bool,
    pub days_value: u64,
    pub size_value: u64,
    pub settle_index: Option<u64>,
    pub rate: Option<f32>,
}

#[derive(Clone, FromRow, Serialize)]
pub struct WhitelistEntry {
    pub pubkey: String,
    pub created: DateTime<Utc>,
}

#[derive(Clone, FromRow, Serialize)]
pub struct Report {
    pub id: u64,
    #[serde(with = "hex")]
    pub file_id: Vec<u8>,
    pub reporter_id: u64,
    pub event_json: String,
    pub created: DateTime<Utc>,
    pub reviewed: bool,
}

/// Data for grouped report view (aggregated by file_id)
pub struct GroupedReportData {
    pub file_id: Vec<u8>,
    pub report_count: u32,
    pub latest_report_id: u64,
    pub reporter_pubkey: Vec<u8>,
    pub reason: String,
    pub created: DateTime<Utc>,
}

/// Database row for a label model configuration.
#[cfg(feature = "labels")]
#[derive(Clone, FromRow, Serialize)]
pub struct LabelModel {
    pub name: String,
    #[sqlx(rename = "model_type")]
    pub model_type: String,
    pub config: String,
}

#[derive(Clone, Default)]
pub struct FileListFilter {
    pub mime_type: Option<String>,
    pub label: Option<String>,
}

type CachedFile = (Instant, Option<FileUpload>);
type ReportRow = (Vec<u8>, i64, u64, u64, String, DateTime<Utc>);

#[derive(Clone)]
pub struct Database {
    pub(crate) pool: sqlx::pool::Pool<sqlx::mysql::MySql>,
    file_cache: Arc<DashMap<Vec<u8>, CachedFile>>,
    body_cache: Arc<DashMap<Vec<u8>, (Instant, Bytes)>>,
    body_cache_bytes: Arc<AtomicUsize>,
    user_ids: Arc<DashMap<Vec<u8>, u64>>,
}

const FILE_CACHE_TTL: Duration = Duration::from_secs(30);
const FILE_CACHE_MISS_TTL: Duration = Duration::from_secs(5);
const FILE_CACHE_MAX_ENTRIES: usize = 50_000;
pub const BODY_CACHE_MAX_BLOB: usize = 256 * 1024;
const BODY_CACHE_MAX_BYTES: usize = 128 * 1024 * 1024;
const USER_ID_CACHE_MAX_ENTRIES: usize = 100_000;
const DB_POOL_SIZE: u32 = 32;

impl Database {
    pub async fn new(conn: &str) -> Result<Self, Error> {
        let db = sqlx::mysql::MySqlPoolOptions::new()
            .max_connections(DB_POOL_SIZE)
            .connect(conn)
            .await?;
        Ok(Self::from_pool(db))
    }

    pub fn from_pool(pool: sqlx::pool::Pool<sqlx::mysql::MySql>) -> Self {
        Self {
            pool,
            file_cache: Arc::new(DashMap::new()),
            body_cache: Arc::new(DashMap::new()),
            body_cache_bytes: Arc::new(AtomicUsize::new(0)),
            user_ids: Arc::new(DashMap::new()),
        }
    }

    pub fn cached_body(&self, file: &[u8]) -> Option<Bytes> {
        let entry = self.body_cache.get(file)?;
        if entry.0.elapsed() < FILE_CACHE_TTL {
            Some(entry.1.clone())
        } else {
            None
        }
    }

    pub fn remember_body(&self, file: &[u8], body: Bytes) {
        if body.len() > BODY_CACHE_MAX_BLOB {
            return;
        }
        let added = body.len();
        if self.body_cache_bytes.load(Ordering::Relaxed) + added > BODY_CACHE_MAX_BYTES {
            self.body_cache.clear();
            self.body_cache_bytes.store(0, Ordering::Relaxed);
        }
        if let Some(old) = self
            .body_cache
            .insert(file.to_vec(), (Instant::now(), body))
        {
            self.body_cache_bytes
                .fetch_sub(old.1.len(), Ordering::Relaxed);
        }
        self.body_cache_bytes.fetch_add(added, Ordering::Relaxed);
    }

    pub async fn get_file_cached(&self, file: &Vec<u8>) -> Result<Option<FileUpload>, Error> {
        if let Some(entry) = self.file_cache.get(file) {
            let ttl = if entry.1.is_some() {
                FILE_CACHE_TTL
            } else {
                FILE_CACHE_MISS_TTL
            };
            if entry.0.elapsed() < ttl {
                return Ok(entry.1.clone());
            }
        }
        let found = self.get_file(file).await?;
        if self.file_cache.len() >= FILE_CACHE_MAX_ENTRIES {
            self.file_cache.clear();
        }
        self.file_cache
            .insert(file.clone(), (Instant::now(), found.clone()));
        Ok(found)
    }

    pub(crate) fn forget_files<'a>(&self, ids: impl IntoIterator<Item = &'a [u8]>) {
        for id in ids {
            self.file_cache.remove(id);
            if let Some((_, old)) = self.body_cache.remove(id) {
                self.body_cache_bytes
                    .fetch_sub(old.1.len(), Ordering::Relaxed);
            }
        }
    }

    pub async fn migrate(&self) -> Result<(), MigrateError> {
        sqlx::migrate!("./migrations/").run(&self.pool).await
    }

    pub async fn upsert_user(&self, pubkey: &Vec<u8>) -> Result<u64, Error> {
        if let Some(id) = self.user_ids.get(pubkey) {
            return Ok(*id);
        }
        let id = self.upsert_user_uncached(pubkey).await?;
        if self.user_ids.len() >= USER_ID_CACHE_MAX_ENTRIES {
            self.user_ids.clear();
        }
        self.user_ids.insert(pubkey.clone(), id);
        Ok(id)
    }

    async fn upsert_user_uncached(&self, pubkey: &Vec<u8>) -> Result<u64, Error> {
        let res = sqlx::query("insert ignore into users(pubkey) values(?) returning id")
            .bind(pubkey)
            .fetch_optional(&self.pool)
            .await?;
        let user_id = match res {
            None => sqlx::query("select id from users where pubkey = ?")
                .bind(pubkey)
                .fetch_one(&self.pool)
                .await?
                .try_get(0)?,
            Some(res) => res.try_get(0)?,
        };

        Ok(user_id)
    }

    /// Ban a pubkey, blocking every authenticated write path.
    ///
    /// Inserts the user row if it does not exist yet, so a pubkey can be banned
    /// before it has ever touched the API.
    pub async fn ban_user(&self, pubkey: &Vec<u8>, reason: Option<&str>) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        // Insert ignore rather than an upsert: columns added by later migrations
        // (paid_size) are NOT NULL without a default, which strict mode rejects
        // unless the row insert is ignorable.
        sqlx::query("insert ignore into users(pubkey, is_admin) values(?, 0)")
            .bind(pubkey)
            .execute(&mut *tx)
            .await?;
        sqlx::query("update users set banned = 1, ban_reason = ? where pubkey = ?")
            .bind(reason)
            .bind(pubkey)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Lift a ban on `pubkey`. Does nothing if the user does not exist.
    pub async fn unban_user(&self, pubkey: &Vec<u8>) -> Result<(), Error> {
        sqlx::query("update users set banned = 0, ban_reason = null where pubkey = ?")
            .bind(pubkey)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Returns `true` if `pubkey` is banned. Unknown pubkeys are not banned.
    pub async fn is_user_banned(&self, pubkey: &Vec<u8>) -> Result<bool, Error> {
        let row = sqlx::query("select banned from users where pubkey = ?")
            .bind(pubkey)
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(r) => r.try_get(0),
            None => Ok(false),
        }
    }

    /// Grant admin privileges to the user identified by `pubkey`.
    pub async fn promote_to_admin(&self, pubkey: &Vec<u8>) -> Result<(), Error> {
        sqlx::query("update users set is_admin = 1 where pubkey = ?")
            .bind(pubkey)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Create the first admin user atomically.
    ///
    /// The `is_admin` flag is only set if no admin exists yet, so concurrent
    /// setup requests can't both be promoted. Returns the user id and whether
    /// the caller was granted admin.
    pub async fn upsert_first_admin(&self, pubkey: &Vec<u8>) -> Result<(u64, bool), Error> {
        // The `on duplicate key` branch must also promote: a users row is created
        // by any upload or quota check, so an operator whose key already touched
        // the API would otherwise be permanently unable to complete setup.
        sqlx::query(
            "insert into users(pubkey, is_admin) values(?, not exists(select 1 from (select id from users where is_admin = 1 limit 1) a)) \
             on duplicate key update \
               is_admin = greatest(is_admin, not exists(select 1 from (select id from users where is_admin = 1 limit 1) a))",
        )
        .bind(pubkey)
        .execute(&self.pool)
        .await?;
        let row = sqlx::query("select id, is_admin from users where pubkey = ?")
            .bind(pubkey)
            .fetch_one(&self.pool)
            .await?;
        Ok((row.try_get(0)?, row.try_get(1)?))
    }

    pub async fn get_user(&self, pubkey: &Vec<u8>) -> Result<User, Error> {
        sqlx::query_as("select * from users where pubkey = ?")
            .bind(pubkey)
            .fetch_one(&self.pool)
            .await
    }

    pub async fn get_user_by_id(&self, user_id: u64) -> Result<User, Error> {
        sqlx::query_as("select * from users where id = ?")
            .bind(user_id)
            .fetch_one(&self.pool)
            .await
    }

    pub async fn get_user_stats(&self, id: u64) -> Result<UserStats, Error> {
        sqlx::query_as(
            "select cast(count(user_uploads.file) as unsigned integer) as file_count, \
        cast(coalesce(sum(uploads.size), 0) as unsigned integer) as total_size \
        from user_uploads,uploads \
        where user_uploads.user_id = ? \
        and user_uploads.file = uploads.id",
        )
        .bind(id)
        .fetch_one(&self.pool)
        .await
    }

    pub async fn list_users(
        &self,
        sort: UserSort,
        order: SortOrder,
        banned: bool,
        with_balance: bool,
        offset: u32,
        limit: u32,
    ) -> Result<(Vec<UserSummary>, i64), Error> {
        let mut filter = String::new();
        if banned {
            filter.push_str(" and u.banned = 1");
        }
        if with_balance {
            filter.push_str(" and u.paid_until > current_timestamp");
        }
        let direction = match order {
            SortOrder::Asc => "asc",
            SortOrder::Desc => "desc",
        };
        let columns = "u.pubkey, u.created, u.is_admin, u.banned, u.paid_until, \
             cast(coalesce(a.file_count, 0) as unsigned) as file_count, \
             cast(coalesce(a.total_size, 0) as unsigned) as total_size, \
             cast(coalesce(a.egress_bytes, 0) as unsigned) as egress_bytes, \
             a.traffic_ratio as traffic_ratio, \
             a.last_upload as last_upload";
        let by_usage = !matches!(sort, UserSort::Created);
        let sql = if by_usage {
            let column = match sort {
                UserSort::Size => "a.total_size",
                UserSort::Uploads => "a.file_count",
                UserSort::Egress => "a.egress_bytes",
                UserSort::Ratio => "a.traffic_ratio",
                _ => "a.last_upload",
            };
            format!(
                "select {columns} from user_usage a \
                 join users u on u.id = a.user_id \
                 where 1 = 1{filter} \
                 order by {column} {direction}, a.user_id {direction} \
                 limit ? offset ?"
            )
        } else {
            format!(
                "select {columns} from \
                 (select * from users u where 1 = 1{filter} \
                  order by u.created {direction}, u.id asc limit ? offset ?) u \
                 left join user_usage a on a.user_id = u.id \
                 order by u.created {direction}, u.id asc"
            )
        };
        let users: Vec<UserSummary> = sqlx::query_as(&sql)
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await?;
        let count_sql = if by_usage && filter.is_empty() {
            "select count(*) from user_usage".to_string()
        } else if by_usage {
            format!(
                "select count(*) from user_usage a join users u on u.id = a.user_id where 1 = 1{filter}"
            )
        } else {
            format!("select count(*) from users u where 1 = 1{filter}")
        };
        let count: i64 = sqlx::query(&count_sql)
        .fetch_one(&self.pool)
        .await?
        .try_get(0)?;
        Ok((users, count))
    }

    pub async fn refresh_user_usage(&self) -> Result<(), Error> {
        sqlx::query(
            "insert into user_usage (user_id, file_count, total_size, egress_bytes, last_upload) \
             select uu.user_id, count(*), cast(sum(up.size) as unsigned), \
             cast(sum(coalesce(fs.egress_bytes, 0)) as unsigned), max(uu.created) \
             from user_uploads uu \
             join uploads up on up.id = uu.file \
             left join file_stats fs on fs.file = uu.file \
             group by uu.user_id \
             on duplicate key update file_count = values(file_count), total_size = values(total_size), \
             egress_bytes = values(egress_bytes), last_upload = values(last_upload)",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "delete a from user_usage a \
             where not exists (select 1 from user_uploads uu where uu.user_id = a.user_id)",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn get_user_id(&self, pubkey: &Vec<u8>) -> Result<u64, Error> {
        sqlx::query("select id from users where pubkey = ?")
            .bind(pubkey)
            .fetch_one(&self.pool)
            .await?
            .try_get(0)
    }

    /// Return the number of admin users.
    ///
    /// Used to determine whether setup mode is active: if no admins exist the
    /// server has not yet been configured and the onboarding flow should run.
    pub async fn get_admin_count(&self) -> Result<i64, Error> {
        sqlx::query("select count(id) from users where is_admin = 1")
            .fetch_one(&self.pool)
            .await?
            .try_get(0)
    }

    pub async fn add_file(&self, file: &FileUpload, user_id: Option<u64>) -> Result<(), Error> {
        self.forget_files([file.id.as_slice()]);
        let mut tx = self.pool.begin().await?;
        let q = sqlx::query("insert ignore into \
        uploads(id,name,size,mime_type,blur_hash,width,height,alt,created,duration,bitrate,review_state,banned) values(?,?,?,?,?,?,?,?,?,?,?,?,?)")
            .bind(&file.id)
            .bind(&file.name)
            .bind(file.size)
            .bind(&file.mime_type)
            .bind(&file.blur_hash)
            .bind(file.width)
            .bind(file.height)
            .bind(&file.alt)
            .bind(file.created)
            .bind(file.duration)
            .bind(file.bitrate)
            .bind(&file.review_state)
            .bind(file.banned);
        tx.execute(q).await?;

        if let Some(uid) = user_id {
            let q2 = sqlx::query("insert ignore into user_uploads(file,user_id) values(?,?)")
                .bind(&file.id)
                .bind(uid);
            tx.execute(q2).await?;
        }

        #[cfg(feature = "labels")]
        for lbl in &file.labels {
            let q3 =
                sqlx::query("insert ignore into upload_labels(file,label,model,confidence) values(?,?,?,?)")
                    .bind(&file.id)
                    .bind(&lbl.label)
                    .bind(&lbl.model)
                    .bind(lbl.confidence);
            tx.execute(q3).await?;
        }

        #[cfg(feature = "media-compression")]
        if let Some(hash) = file.phash {
            let bands = hash_bands(&hash);
            sqlx::query(
                "insert ignore into upload_phash(file, band0, band1, band2, band3) \
                 values(?, ?, ?, ?, ?)",
            )
            .bind(&file.id)
            .bind(bands[0])
            .bind(bands[1])
            .bind(bands[2])
            .bind(bands[3])
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        self.forget_files([file.id.as_slice()]);
        Ok(())
    }

    /// Determine the review state for a file based on its labels and the configured flag terms.
    ///
    /// Returns `ReviewState::LabelFlagged` if any label name contains one of the flag terms
    /// (case-insensitive substring match). Otherwise returns `ReviewState::None`.
    #[cfg(feature = "labels")]
    pub fn review_state_for_labels(labels: &[FileLabel], flag_terms: &[String]) -> ReviewState {
        let lowered: Vec<String> = labels.iter().map(|l| l.label.to_lowercase()).collect();
        for term in flag_terms {
            let parts = Self::term_parts(term);
            if !parts.is_empty()
                && parts
                    .iter()
                    .all(|p| lowered.iter().any(|l| l.contains(p.as_str())))
            {
                return ReviewState::LabelFlagged;
            }
        }
        ReviewState::None
    }

    pub fn term_parts(term: &str) -> Vec<String> {
        let mut parts: Vec<String> = term
            .split('+')
            .map(|p| p.trim().to_lowercase())
            .filter(|p| !p.is_empty())
            .collect();
        parts.sort();
        parts.dedup();
        parts
    }

    pub fn canonical_term(term: &str) -> String {
        Self::term_parts(term).join("+")
    }

    #[cfg(feature = "labels")]
    pub fn matching_term<'a>(label: &str, terms: &'a [String]) -> Option<&'a String> {
        let lower = label.to_lowercase();
        terms.iter().find(|t| {
            let parts = Self::term_parts(t);
            !parts.is_empty() && parts.iter().all(|p| lower.contains(p))
        })
    }

    #[cfg(feature = "labels")]
    pub fn combination_match<'a>(
        labels: &[(String, f32)],
        terms: &'a [String],
        min_confidence: f32,
    ) -> Option<(&'a String, String, f32)> {
        let mut best: Option<(&'a String, String, f32)> = None;
        for term in terms {
            let parts = Self::term_parts(term);
            if parts.is_empty() {
                continue;
            }
            let mut names: Vec<String> = Vec::new();
            let mut confidence = f32::MAX;
            for part in &parts {
                let top = labels
                    .iter()
                    .filter(|(l, s)| *s >= min_confidence && l.to_lowercase().contains(part))
                    .max_by(|a, b| a.1.total_cmp(&b.1));
                let Some((label, score)) = top else {
                    names.clear();
                    break;
                };
                if !names.contains(label) {
                    names.push(label.clone());
                }
                confidence = confidence.min(*score);
            }
            if names.is_empty() {
                continue;
            }
            if best.as_ref().is_none_or(|(_, _, c)| confidence > *c) {
                best = Some((term, names.join(", "), confidence));
            }
        }
        best
    }

    pub async fn get_file(&self, file: &Vec<u8>) -> Result<Option<FileUpload>, Error> {
        #[allow(unused_mut)]
        let mut result: Option<FileUpload> = sqlx::query_as("select * from uploads where id = ?")
            .bind(file)
            .fetch_optional(&self.pool)
            .await?;
        #[cfg(feature = "labels")]
        if let Some(ref mut f) = result {
            self.populate_labels(f).await?;
        }
        Ok(result)
    }

    /// Fetch multiple files by id in a single query, keyed by file id.
    pub async fn get_files_batch(
        &self,
        file_ids: &[&[u8]],
    ) -> Result<std::collections::HashMap<Vec<u8>, FileUpload>, Error> {
        use std::collections::HashMap;
        if file_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut qb = QueryBuilder::new("select * from uploads where id in (");
        let mut sep = qb.separated(", ");
        for id in file_ids {
            sep.push_bind(*id);
        }
        sep.push_unseparated(")");
        #[allow(unused_mut)]
        let mut files: Vec<FileUpload> = qb.build_query_as().fetch_all(&self.pool).await?;
        #[cfg(feature = "labels")]
        self.populate_labels_vec(&mut files).await?;
        Ok(files.into_iter().map(|f| (f.id.clone(), f)).collect())
    }

    pub async fn get_file_owners(&self, file: &Vec<u8>) -> Result<Vec<User>, Error> {
        sqlx::query_as(
            "select users.* from users, user_uploads \
        where users.id = user_uploads.user_id \
        and user_uploads.file = ?",
        )
        .bind(file)
        .fetch_all(&self.pool)
        .await
    }

    /// Fetch owners for multiple files in a single query, returning a map
    /// keyed by file id.
    pub async fn get_file_owners_batch(
        &self,
        file_ids: &[&[u8]],
    ) -> Result<std::collections::HashMap<Vec<u8>, Vec<User>>, Error> {
        use std::collections::HashMap;
        if file_ids.is_empty() {
            return Ok(HashMap::new());
        }
        // We need the file id in the result to group by, so select it alongside user columns.
        let mut qb = sqlx::QueryBuilder::new(
            "select uu.file, u.* from users u \
             join user_uploads uu on u.id = uu.user_id \
             where uu.file in (",
        );
        let mut sep = qb.separated(", ");
        for id in file_ids {
            sep.push_bind(*id);
        }
        sep.push_unseparated(")");
        let rows: Vec<sqlx::mysql::MySqlRow> = qb.build().fetch_all(&self.pool).await?;
        let mut map: HashMap<Vec<u8>, Vec<User>> = HashMap::new();
        for row in rows {
            use sqlx::Row;
            let file_id: Vec<u8> = row.try_get("file")?;
            let user = User {
                id: row.try_get("id")?,
                pubkey: row.try_get("pubkey")?,
                created: row.try_get("created")?,
                is_admin: row.try_get("is_admin")?,
                banned: row.try_get("banned")?,
                ban_reason: row.try_get("ban_reason")?,
                #[cfg(feature = "payments")]
                paid_until: row.try_get("paid_until")?,
                #[cfg(feature = "payments")]
                paid_size: row.try_get("paid_size")?,
            };
            map.entry(file_id).or_default().push(user);
        }
        Ok(map)
    }

    #[cfg(feature = "labels")]
    pub async fn get_file_labels(&self, file: &Vec<u8>) -> Result<Vec<FileLabel>, Error> {
        sqlx::query_as("select * from upload_labels where file = ?")
            .bind(file)
            .fetch_all(&self.pool)
            .await
    }

    #[cfg(feature = "labels")]
    pub async fn files_with_stored_labels(
        &self,
        after: &[u8],
        limit: i64,
    ) -> Result<Vec<Vec<u8>>, Error> {
        sqlx::query_scalar(
            "select distinct l.file from upload_labels l \
             join uploads u on u.id = l.file \
             where u.banned = false and l.file > ? order by l.file limit ?",
        )
        .bind(after)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
    }

    #[cfg(feature = "labels")]
    pub async fn populate_labels(&self, file: &mut FileUpload) -> Result<(), Error> {
        file.labels = self.get_file_labels(&file.id).await?;
        Ok(())
    }

    #[cfg(feature = "labels")]
    pub async fn populate_labels_vec(&self, files: &mut [FileUpload]) -> Result<(), Error> {
        if files.is_empty() {
            return Ok(());
        }
        let ids: Vec<&[u8]> = files.iter().map(|f| f.id.as_slice()).collect();
        let labels = self.get_file_labels_batch(&ids).await?;
        for file in files.iter_mut() {
            if let Some(fl) = labels.get(file.id.as_slice()) {
                file.labels = fl.clone();
            }
        }
        Ok(())
    }

    /// Fetch labels for multiple files in a single query, returning a map
    /// keyed by file id.
    #[cfg(feature = "labels")]
    pub async fn get_file_labels_batch(
        &self,
        file_ids: &[&[u8]],
    ) -> Result<std::collections::HashMap<Vec<u8>, Vec<FileLabel>>, Error> {
        use std::collections::HashMap;
        if file_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut qb = sqlx::QueryBuilder::new("select * from upload_labels where file in (");
        let mut sep = qb.separated(", ");
        for id in file_ids {
            sep.push_bind(*id);
        }
        sep.push_unseparated(")");
        let all_labels: Vec<FileLabel> = qb.build_query_as().fetch_all(&self.pool).await?;
        let mut map: HashMap<Vec<u8>, Vec<FileLabel>> = HashMap::new();
        for label in all_labels {
            map.entry(label.file.clone()).or_default().push(label);
        }
        Ok(map)
    }

    pub async fn delete_file_owner(&self, file: &Vec<u8>, owner: u64) -> Result<(), Error> {
        sqlx::query("delete from user_uploads where file = ? and user_id = ?")
            .bind(file)
            .bind(owner)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn delete_all_file_owner(&self, file: &Vec<u8>) -> Result<(), Error> {
        sqlx::query("delete from user_uploads where file = ?")
            .bind(file)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn delete_file(&self, file: &Vec<u8>) -> Result<(), Error> {
        self.forget_files([file.as_slice()]);
        sqlx::query("delete from uploads where id = ?")
            .bind(file)
            .execute(&self.pool)
            .await?;
        self.forget_files([file.as_slice()]);
        // Clean up auxiliary rows that reference the file (FK cascades cover
        // reports and phash, but be explicit for tables without cascades).
        for q in [
            "delete from file_stats where file = ?",
            "delete from upload_labels where file = ?",
        ] {
            if let Err(e) = sqlx::query(q).bind(file).execute(&self.pool).await {
                log::warn!("Failed to clean up file references: {}", e);
            }
        }
        Ok(())
    }

    /// Mark a file as banned: removes all ownership records and sets `banned = true`.
    /// The row is intentionally kept so re-uploads of the same hash are rejected.
    pub async fn ban_file(&self, file: &[u8]) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("delete from user_uploads where file = ?")
            .bind(file)
            .execute(&mut *tx)
            .await?;
        sqlx::query("update uploads set banned = true where id = ?")
            .bind(file)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.forget_files([file]);
        Ok(())
    }

    /// Returns true if the file hash exists and has been banned.
    pub async fn is_file_banned(&self, file: &[u8]) -> Result<bool, Error> {
        let row = sqlx::query("select banned from uploads where id = ?")
            .bind(file)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row
            .map(|r| r.try_get::<bool, _>(0).unwrap_or(false))
            .unwrap_or(false))
    }

    pub async fn list_files(
        &self,
        pubkey: &Vec<u8>,
        offset: u32,
        limit: u32,
    ) -> Result<(Vec<FileUpload>, i64), Error> {
        #[allow(unused_mut)]
        let mut results: Vec<FileUpload> = sqlx::query_as(
            "select uploads.* from uploads, users, user_uploads \
            where users.pubkey = ? \
            and users.id = user_uploads.user_id \
            and user_uploads.file = uploads.id \
            and uploads.banned = false \
            order by uploads.created desc \
            limit ? offset ?",
        )
        .bind(pubkey)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        let count: i64 = sqlx::query(
            "select count(uploads.id) from uploads, users, user_uploads \
            where users.pubkey = ? \
            and users.id = user_uploads.user_id \
            and user_uploads.file = uploads.id \
            and uploads.banned = false",
        )
        .bind(pubkey)
        .fetch_one(&self.pool)
        .await?
        .try_get(0)?;

        #[cfg(feature = "labels")]
        self.populate_labels_vec(&mut results).await?;

        Ok((results, count))
    }

    /// List files with cursor-based pagination (BUD-12).
    ///
    /// Returns files sorted by created date descending, starting after the cursor.
    /// The cursor should be the sha256 hash of the last file from the previous page.
    pub async fn list_files_cursor(
        &self,
        pubkey: &Vec<u8>,
        cursor: Option<&str>,
        limit: u32,
    ) -> Result<Vec<FileUpload>, Error> {
        #[cfg_attr(not(feature = "labels"), allow(unused_mut))]
        let mut results: Vec<FileUpload> = match cursor {
            Some(cursor_hash) => {
                let cursor_bytes = match hex::decode(cursor_hash) {
                    Ok(b) if b.len() == 32 => b,
                    // Invalid cursor, return empty result
                    _ => return Ok(vec![]),
                };
                // Look up the cursor row so we can keyset-paginate on
                // (created, id) — comparing created directly against the raw
                // hash bytes would be meaningless.
                let cursor_row: Option<(DateTime<Utc>,)> = sqlx::query_as(
                    "select created from uploads where id = ?",
                )
                .bind(&cursor_bytes)
                .fetch_optional(&self.pool)
                .await?;
                let (cursor_created,) = match cursor_row {
                    Some(r) => r,
                    None => return Ok(vec![]),
                };
                sqlx::query_as(
                    "select uploads.* from uploads, users, user_uploads \
                    where users.pubkey = ? \
                    and users.id = user_uploads.user_id \
                    and user_uploads.file = uploads.id \
                    and uploads.banned = false \
                    and (uploads.created < ? or (uploads.created = ? and uploads.id < ?)) \
                    order by uploads.created desc, uploads.id desc \
                    limit ?",
                )
                .bind(pubkey)
                .bind(cursor_created)
                .bind(cursor_created)
                .bind(&cursor_bytes)
                .bind(limit)
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query_as(
                    "select uploads.* from uploads, users, user_uploads \
                    where users.pubkey = ? \
                    and users.id = user_uploads.user_id \
                    and user_uploads.file = uploads.id \
                    and uploads.banned = false \
                    order by uploads.created desc, uploads.id desc \
                    limit ?",
                )
                .bind(pubkey)
                .bind(limit)
                .fetch_all(&self.pool)
                .await?
            }
        };

        #[cfg(feature = "labels")]
        self.populate_labels_vec(&mut results).await?;

        Ok(results)
    }

    /// List a user's own files joined with their access statistics.
    ///
    /// Returns a page of `(FileUpload, FileStats)` tuples ordered by the
    /// requested column, plus the total un-paged count.
    pub async fn list_files_with_stats(
        &self,
        pubkey: &[u8],
        offset: u32,
        limit: u32,
        filter: FileListFilter,
        sort: FileStatSort,
        order: SortOrder,
    ) -> Result<(Vec<(FileUpload, FileStats)>, i64), Error> {
        let FileListFilter { mime_type, label } = filter;
        let Some(label_parts) = self.resolve_label_filter(&label).await? else {
            return Ok((Vec::new(), 0));
        };
        let order_sql = match order {
            SortOrder::Desc => "desc",
            SortOrder::Asc => "asc",
        };
        // Use INNER JOIN on file_stats when sorting by a stats column so that
        // nulls never appear in the sort key; LEFT JOIN otherwise so that files
        // with no recorded downloads are still included.
        let (stats_join, sort_col) = match sort {
            FileStatSort::Created | FileStatSort::Size => (
                "left join file_stats fs on fs.file = uploads.id",
                if matches!(sort, FileStatSort::Size) {
                    "uploads.size"
                } else {
                    "uploads.created"
                },
            ),
            FileStatSort::EgressBytes => (
                "inner join file_stats fs on fs.file = uploads.id",
                "fs.egress_bytes",
            ),
            FileStatSort::DownloadCount => (
                "inner join file_stats fs on fs.file = uploads.id",
                "(fs.egress_bytes / uploads.size)",
            ),
            FileStatSort::LastAccessed => (
                "inner join file_stats fs on fs.file = uploads.id",
                "fs.last_accessed",
            ),
        };

        let mut q = QueryBuilder::new(
            "select uploads.*, \
             coalesce(fs.last_accessed, null) as last_accessed, \
             cast(coalesce(fs.egress_bytes, 0) as unsigned) as egress_bytes \
             from uploads \
             join users on users.pubkey = ",
        );
        q.push_bind(pubkey);
        q.push(" join user_uploads on user_uploads.user_id = users.id and user_uploads.file = uploads.id ");
        q.push(stats_join);
        q.push(" where uploads.banned = false ");
        Self::build_user_files_where(&mut q, &mime_type, &label_parts);
        q.push(format!("order by {} {} limit ", sort_col, order_sql));
        q.push_bind(limit);
        q.push(" offset ");
        q.push_bind(offset);

        #[allow(unused_mut)]
        let mut results: Vec<FileUploadWithStats> =
            q.build_query_as().fetch_all(&self.pool).await?;

        let mut cq = QueryBuilder::new(
            "select count(uploads.id) from uploads \
             join users on users.pubkey = ",
        );
        cq.push_bind(pubkey);
        cq.push(
            " join user_uploads on user_uploads.user_id = users.id \
             and user_uploads.file = uploads.id \
             where uploads.banned = false ",
        );
        Self::build_user_files_where(&mut cq, &mime_type, &label_parts);
        let count: i64 = cq.build().fetch_one(&self.pool).await?.try_get(0)?;

        #[cfg(feature = "labels")]
        {
            let mut uploads: Vec<FileUpload> = results.iter().map(|r| r.upload.clone()).collect();
            self.populate_labels_vec(&mut uploads).await?;
            for (row, upload) in results.iter_mut().zip(uploads) {
                row.upload.labels = upload.labels;
            }
        }

        Ok((
            results.into_iter().map(|r| (r.upload, r.stats)).collect(),
            count,
        ))
    }

    pub(crate) async fn resolve_label_filter(
        &self,
        filter: &Option<String>,
    ) -> Result<Option<Vec<Vec<String>>>, Error> {
        let Some(filter) = filter else {
            return Ok(Some(Vec::new()));
        };
        let mut resolved = Vec::new();
        for part in Self::term_parts(filter) {
            let escaped = part
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            let names: Vec<(String,)> = sqlx::query_as(
                "select distinct label from upload_labels where lower(label) like ? limit 1000",
            )
            .bind(format!("%{}%", escaped))
            .fetch_all(&self.pool)
            .await?;
            if names.is_empty() {
                return Ok(None);
            }
            resolved.push(names.into_iter().map(|(n,)| n).collect());
        }
        Ok(Some(resolved))
    }

    /// Append optional WHERE clauses for user file queries.
    fn build_user_files_where<'a>(
        qb: &mut QueryBuilder<'a, sqlx::MySql>,
        mime_type: &'a Option<String>,
        label: &'a [Vec<String>],
    ) {
        if let Some(m) = mime_type {
            qb.push("and uploads.mime_type like ");
            qb.push_bind(format!("%{}%", m));
            qb.push(" ");
        }
        Self::push_label_combination(qb, label, "uploads");
    }

    pub(crate) fn push_label_combination<'a>(
        qb: &mut QueryBuilder<'a, sqlx::MySql>,
        parts: &'a [Vec<String>],
        table: &str,
    ) {
        for names in parts {
            qb.push(format!(
                "and exists (select 1 from upload_labels ul where ul.file = {}.id and ul.label in (",
                table
            ));
            let mut sep = qb.separated(", ");
            for n in names {
                sep.push_bind(n.as_str());
            }
            sep.push_unseparated(")) ");
        }
    }

    pub async fn get_user_file_ids(&self, pubkey: &Vec<u8>) -> Result<Vec<Vec<u8>>, Error> {
        let results: Vec<(Vec<u8>,)> = sqlx::query_as(
            "select uploads.id from uploads, users, user_uploads \
            where users.pubkey = ? \
            and users.id = user_uploads.user_id \
            and user_uploads.file = uploads.id",
        )
        .bind(pubkey)
        .fetch_all(&self.pool)
        .await?;

        Ok(results.into_iter().map(|(id,)| id).collect())
    }

    /// Delete all files owned by a user and return their IDs so the caller can
    /// remove the physical files. Runs in a single transaction:
    ///   1. collect the file IDs
    ///   2. delete all user_uploads rows for this user
    ///   3. delete all uploads rows that now have no remaining owners
    pub async fn purge_user_files(&self, pubkey: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        let mut tx = self.pool.begin().await?;

        // Collect file IDs owned by this user
        let ids: Vec<(Vec<u8>,)> = sqlx::query_as(
            "select uu.file from user_uploads uu \
             join users u on u.id = uu.user_id \
             where u.pubkey = ?",
        )
        .bind(pubkey)
        .fetch_all(&mut *tx)
        .await?;

        if ids.is_empty() {
            return Ok(vec![]);
        }

        // Remove ownership records for this user
        sqlx::query(
            "delete uu from user_uploads uu \
             join users u on u.id = uu.user_id \
             where u.pubkey = ?",
        )
        .bind(pubkey)
        .execute(&mut *tx)
        .await?;

        // Remove upload rows that have no remaining owners
        sqlx::query(
            "delete u from uploads u \
             left join user_uploads uu on uu.file = u.id \
             where uu.file is null and u.banned = false",
        )
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        self.file_cache.clear();

        Ok(ids.into_iter().map(|(id,)| id).collect())
    }

    /// Add a new report to the database
    pub async fn add_report(
        &self,
        file_id: &[u8],
        reporter_id: u64,
        event_json: &str,
    ) -> Result<(), Error> {
        sqlx::query("insert into reports (file_id, reporter_id, event_json) values (?, ?, ?)")
            .bind(file_id)
            .bind(reporter_id)
            .bind(event_json)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// List reports with pagination for admin view
    pub async fn list_reports(&self, offset: u32, limit: u32) -> Result<(Vec<Report>, i64), Error> {
        let reports: Vec<Report> = sqlx::query_as(
            "select id, file_id, CAST(reporter_id AS UNSIGNED) as reporter_id, event_json, created, reviewed from reports where reviewed = false order by created desc limit ? offset ?"
        )
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await?;

        let count: i64 = sqlx::query("select count(id) from reports where reviewed = false")
            .fetch_one(&self.pool)
            .await?
            .try_get(0)?;

        Ok((reports, count))
    }

    /// Get reports for a specific file
    pub async fn get_file_reports(&self, file_id: &[u8]) -> Result<Vec<Report>, Error> {
        sqlx::query_as(
            "select id, file_id, CAST(reporter_id AS UNSIGNED) as reporter_id, event_json, created, reviewed from reports where file_id = ? order by created desc"
        )
            .bind(file_id)
            .fetch_all(&self.pool)
            .await
    }

    /// Mark a report as reviewed (used for acknowledging)
    pub async fn mark_report_reviewed(&self, report_id: u64) -> Result<(), Error> {
        sqlx::query("update reports set reviewed = true where id = ?")
            .bind(report_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Delete multiple reports by ID
    pub async fn delete_reports(&self, report_ids: &[u64]) -> Result<(), Error> {
        if report_ids.is_empty() {
            return Ok(());
        }
        let mut qb = QueryBuilder::new("delete from reports where id in (");
        let mut sep = qb.separated(", ");
        for id in report_ids {
            sep.push_bind(id);
        }
        sep.push_unseparated(")");
        qb.build().execute(&self.pool).await?;
        Ok(())
    }

    /// List reports grouped by file_id, returning the latest report for each file
    pub async fn list_reports_grouped(
        &self,
        offset: u32,
        limit: u32,
    ) -> Result<(Vec<GroupedReportData>, i64), Error> {
        // Get grouped reports with latest report details
        let results: Vec<ReportRow> = sqlx::query(
            "SELECT 
                r.file_id,
                COUNT(*) as report_count,
                r.id as latest_report_id,
                CAST(r.reporter_id AS UNSIGNED) as reporter_id,
                r.event_json,
                r.created
            FROM reports r
            INNER JOIN (
                SELECT file_id, MAX(created) as max_created
                FROM reports
                WHERE reviewed = false
                GROUP BY file_id
            ) latest ON r.file_id = latest.file_id AND r.created = latest.max_created
            WHERE r.reviewed = false
            GROUP BY r.file_id, r.id, r.reporter_id, r.event_json, r.created
            ORDER BY r.created DESC
            LIMIT ? OFFSET ?"
        )
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(|row| {
            let file_id: Vec<u8> = row.try_get("file_id")?;
            let report_count: i64 = row.try_get("report_count")?;
            let latest_report_id: u64 = row.try_get("latest_report_id")?;
            let reporter_id: u64 = row.try_get("reporter_id")?;
            let event_json: String = row.try_get("event_json")?;
            let created: DateTime<Utc> = row.try_get("created")?;
            Ok((file_id, report_count, latest_report_id, reporter_id, event_json, created))
        })
        .collect::<Result<Vec<_>, Error>>()?;

        // Get total count of grouped reports
        let count: i64 = sqlx::query(
            "SELECT COUNT(DISTINCT file_id) 
             FROM reports 
             WHERE reviewed = false"
        )
        .fetch_one(&self.pool)
        .await?
        .try_get(0)?;

        // Convert to GroupedReportData
        let mut grouped = Vec::new();
        for (file_id, report_count, latest_report_id, _reporter_id, event_json, created) in results {
            // Extract pubkey and reason from event_json
            let (reporter_pubkey, reason) = match serde_json::from_str::<serde_json::Value>(&event_json) {
                Ok(event) => {
                    let pubkey = event.get("pubkey").and_then(|v| v.as_str()).unwrap_or("");
                    let reason = event.get("content").and_then(|v| v.as_str()).unwrap_or("");
                    (hex::decode(pubkey).unwrap_or_default(), reason.to_string())
                }
                Err(_) => (vec![], "Invalid event data".to_string()),
            };

            grouped.push(GroupedReportData {
                file_id,
                report_count: report_count as u32,
                latest_report_id,
                reporter_pubkey,
                reason,
                created,
            });
        }

        Ok((grouped, count))
    }

    /// Insert a single label for a file (ignores duplicates).
    #[cfg(feature = "labels")]
    pub async fn add_file_label(&self, file_id: &[u8], label: &FileLabel) -> Result<(), Error> {
        sqlx::query(
            "insert into upload_labels(file,label,model,confidence) values(?,?,?,?) \
             on duplicate key update confidence = coalesce(values(confidence), confidence)",
        )
        .bind(file_id)
        .bind(&label.label)
        .bind(&label.model)
        .bind(label.confidence)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Record that `model_name` has labeled `file_id`.
    #[cfg(feature = "labels")]
    pub async fn add_labeled_by(&self, file_id: &[u8], model_name: &str) -> Result<(), Error> {
        sqlx::query("insert ignore into upload_labeled_by(file, model) values(?, ?)")
            .bind(file_id)
            .bind(model_name)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Return image/video uploads not yet labeled by `model_name`.
    #[cfg(feature = "labels")]
    pub async fn get_files_missing_labels(
        &self,
        model_name: &str,
    ) -> Result<Vec<FileUpload>, Error> {
        sqlx::query_as(
            "select * from uploads u \
             where (u.mime_type like 'image/%' or u.mime_type like 'video/%') \
             and not exists (select 1 from upload_labeled_by lb where lb.file = u.id and lb.model = ?) \
             limit 100",
        )
        .bind(model_name)
        .fetch_all(&self.pool)
        .await
    }

    /// Update the review state of a file.
    pub async fn set_file_review_state(
        &self,
        file_id: &[u8],
        state: ReviewState,
    ) -> Result<(), Error> {
        sqlx::query("update uploads set review_state = ? where id = ?")
            .bind(state)
            .bind(file_id)
            .execute(&self.pool)
            .await?;
        self.forget_files([file_id]);
        Ok(())
    }

    pub async fn flag_file_for_review(&self, file_id: &[u8]) -> Result<(), Error> {
        sqlx::query("update uploads set review_state = ? where id = ? and review_state = ?")
            .bind(ReviewState::LabelFlagged)
            .bind(file_id)
            .bind(ReviewState::None)
            .execute(&self.pool)
            .await?;
        self.forget_files([file_id]);
        Ok(())
    }

    /// Set the review state for multiple files in a single query.
    pub async fn set_files_review_state(
        &self,
        file_ids: &[Vec<u8>],
        state: ReviewState,
    ) -> Result<(), Error> {
        if file_ids.is_empty() {
            return Ok(());
        }
        let mut qb = QueryBuilder::new("update uploads set review_state = ");
        qb.push_bind(state);
        qb.push(" where id in (");
        let mut sep = qb.separated(", ");
        for id in file_ids {
            sep.push_bind(id);
        }
        sep.push_unseparated(")");
        qb.build().execute(&self.pool).await?;
        self.forget_files(file_ids.iter().map(|id| id.as_slice()));
        Ok(())
    }

    /// Ban multiple files in a single transaction: removes all ownership
    /// records and sets `banned = true`. Returns the list of IDs that were
    /// successfully banned.
    pub async fn ban_files(&self, file_ids: &[Vec<u8>]) -> Result<(), Error> {
        if file_ids.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;

        let mut qb = QueryBuilder::new("delete from user_uploads where file in (");
        let mut sep = qb.separated(", ");
        for id in file_ids {
            sep.push_bind(id);
        }
        sep.push_unseparated(")");
        qb.build().execute(&mut *tx).await?;

        let mut qb = QueryBuilder::new("update uploads set banned = true where id in (");
        let mut sep = qb.separated(", ");
        for id in file_ids {
            sep.push_bind(id);
        }
        sep.push_unseparated(")");
        qb.build().execute(&mut *tx).await?;

        tx.commit().await?;
        self.forget_files(file_ids.iter().map(|id| id.as_slice()));
        Ok(())
    }

    // ── Database-backed whitelist ───────────────────────────────────────────

    /// Add a pubkey (hex) to the database whitelist.
    /// Uses `INSERT IGNORE` so calling this for an already-present pubkey is safe.
    pub async fn whitelist_add(&self, pubkey_hex: &str) -> Result<(), Error> {
        sqlx::query("insert ignore into whitelist(pubkey) values(?)")
            .bind(pubkey_hex)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Remove a pubkey (hex) from the database whitelist.
    pub async fn whitelist_remove(&self, pubkey_hex: &str) -> Result<(), Error> {
        sqlx::query("delete from whitelist where pubkey = ?")
            .bind(pubkey_hex)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Return all entries in the database whitelist, ordered by creation time.
    pub async fn whitelist_list(&self) -> Result<Vec<WhitelistEntry>, Error> {
        sqlx::query_as("select pubkey, created from whitelist order by created asc")
            .fetch_all(&self.pool)
            .await
    }

    // ── Database-backed dynamic config ─────────────────────────────────────

    /// Return all key/value config overrides stored in the database.
    pub async fn config_list(&self) -> Result<Vec<(String, String)>, Error> {
        let rows = sqlx::query("select `key`, `value` from config order by `key` asc")
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter()
            .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
            .collect()
    }

    /// Seed a config key from the static config file — inserts only if the key
    /// does not already exist, so existing admin overrides are never clobbered.
    pub async fn config_seed(&self, key: &str, value: &str) -> Result<(), Error> {
        sqlx::query("insert ignore into config(`key`, `value`) values(?, ?)")
            .bind(key)
            .bind(value)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Set (upsert) a single config key.
    pub async fn config_set(&self, key: &str, value: &str) -> Result<(), Error> {
        sqlx::query(
            "insert into config(`key`, `value`) values(?, ?) \
             on duplicate key update `value` = values(`value`), `updated` = current_timestamp",
        )
        .bind(key)
        .bind(value)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Delete a single config key (reverting to the static file value).
    pub async fn config_delete(&self, key: &str) -> Result<(), Error> {
        sqlx::query("delete from config where `key` = ?")
            .bind(key)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    #[cfg(feature = "labels")]
    pub async fn record_label_deletion(&self, d: &LabelDeletion) -> Result<(), Error> {
        sqlx::query(
            "insert into label_deletions(file, pubkeys, term, label, model, confidence, reason, dry_run) \
             values(?,?,?,?,?,?,?,?)",
        )
        .bind(&d.file)
        .bind(&d.pubkeys)
        .bind(&d.term)
        .bind(&d.label)
        .bind(&d.model)
        .bind(d.confidence)
        .bind(&d.reason)
        .bind(d.dry_run)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    #[cfg(feature = "labels")]
    pub async fn files_with_label_matching(
        &self,
        term: &str,
        scope: &LabelModelScope,
    ) -> Result<Vec<(Vec<u8>, String, String)>, Error> {
        let Some(parts) = self
            .resolve_label_filter(&Some(term.to_string()))
            .await?
            .filter(|p| !p.is_empty())
        else {
            return Ok(Vec::new());
        };
        let push_skip = |qb: &mut sqlx::QueryBuilder<'_, sqlx::MySql>, alias: &str| {
            let (op, models) = match scope {
                LabelModelScope::Except(m) if m.is_empty() => return,
                LabelModelScope::Except(m) => ("not in", m.clone()),
                LabelModelScope::Only(m) => ("in", vec![m.clone()]),
            };
            qb.push(format!(" and {alias}.model {op} ("));
            let mut sep = qb.separated(", ");
            for m in models {
                sep.push_bind(m);
            }
            sep.push_unseparated(")");
        };
        let mut qb = sqlx::QueryBuilder::<sqlx::MySql>::new(
            "select l.file, min(l.label), min(l.model) from upload_labels l \
             join uploads u on u.id = l.file \
             where u.banned = false and l.label in (",
        );
        let mut sep = qb.separated(", ");
        for n in &parts[0] {
            sep.push_bind(n.as_str());
        }
        sep.push_unseparated(")");
        push_skip(&mut qb, "l");
        for names in &parts[1..] {
            qb.push(" and exists (select 1 from upload_labels l2 where l2.file = l.file and l2.label in (");
            let mut sep = qb.separated(", ");
            for n in names {
                sep.push_bind(n.as_str());
            }
            sep.push_unseparated(")");
            push_skip(&mut qb, "l2");
            qb.push(")");
        }
        qb.push(" group by l.file order by l.file");
        qb.build_query_as().fetch_all(&self.pool).await
    }

    #[cfg(feature = "labels")]
    pub async fn pending_dry_run_deletions(
        &self,
        model: &str,
    ) -> Result<Vec<LabelDeletion>, Error> {
        sqlx::query_as(
            "select d.file, d.pubkeys, d.term, d.label, d.model, d.confidence, d.reason, d.dry_run, d.created \
             from label_deletions d \
             join uploads u on u.id = d.file \
             where d.dry_run = true and d.model = ? and u.banned = false \
             order by d.id desc",
        )
        .bind(model)
        .fetch_all(&self.pool)
        .await
    }

    #[cfg(feature = "labels")]
    pub async fn count_label_deletions(&self) -> Result<u64, Error> {
        let (n,): (i64,) =
            sqlx::query_as("select count(*) from label_deletions where dry_run = false")
                .fetch_one(&self.pool)
                .await?;
        Ok(n as u64)
    }

    #[cfg(feature = "labels")]
    pub async fn list_label_deletions(
        &self,
        dry_run: Option<bool>,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<LabelDeletion>, Error> {
        sqlx::query_as(
            "select file, pubkeys, term, label, model, confidence, reason, dry_run, created \
             from label_deletions where (? is null or dry_run = ?) \
             order by id desc limit ? offset ?",
        )
        .bind(dry_run)
        .bind(dry_run)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await
    }

    /// Get all configured label models from the database.
    #[cfg(feature = "labels")]
    pub async fn get_label_models(&self) -> Result<Vec<LabelModel>, Error> {
        sqlx::query_as("select name, `type` as model_type, config from label_models order by name")
            .fetch_all(&self.pool)
            .await
    }

    /// Add or update a label model.
    #[cfg(feature = "labels")]
    pub async fn add_label_model(
        &self,
        name: &str,
        model_type: &str,
        config: &str,
    ) -> Result<(), Error> {
        sqlx::query(
            "insert into label_models(`name`, `type`, `config`) values(?, ?, ?) \
             on duplicate key update `type` = values(`type`), `config` = values(`config`), `updated` = current_timestamp",
        )
        .bind(name)
        .bind(model_type)
        .bind(config)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Remove a label model by name.
    #[cfg(feature = "labels")]
    pub async fn remove_label_model(&self, name: &str) -> Result<(), Error> {
        sqlx::query("delete from label_models where `name` = ?")
            .bind(name)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Return true if `pubkey_hex` is present in the database whitelist.
    pub async fn whitelist_contains(&self, pubkey_hex: &str) -> Result<bool, Error> {
        let row = sqlx::query("select 1 from whitelist where pubkey = ?")
            .bind(pubkey_hex)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.is_some())
    }

    /// Return true if the database whitelist has at least one entry.
    pub async fn whitelist_is_enabled(&self) -> Result<bool, Error> {
        let row = sqlx::query("select 1 from whitelist limit 1")
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.is_some())
    }

    /// Mark multiple reports as reviewed in a single query.
    pub async fn mark_reports_reviewed(&self, report_ids: &[u64]) -> Result<(), Error> {
        if report_ids.is_empty() {
            return Ok(());
        }
        let mut qb = QueryBuilder::new("update reports set reviewed = true where id in (");
        let mut sep = qb.separated(", ");
        for id in report_ids {
            sep.push_bind(id);
        }
        sep.push_unseparated(")");
        qb.build().execute(&self.pool).await?;
        Ok(())
    }

    /// Count uploads missing media metadata (width/height for images,
    /// width/height/duration/bitrate for videos).
    pub async fn count_missing_media_metadata(&self) -> Result<i64, Error> {
        let row: (i64,) = sqlx::query_as(
            "select count(id) from uploads where \
             (mime_type like 'image/%' and (width is null or height is null)) or \
             (mime_type like 'video/%' and (width is null or height is null or bitrate is null or duration is null))",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(row.0)
    }

    /// Count total media uploads (images + videos).
    pub async fn count_media_files(&self) -> Result<i64, Error> {
        let row: (i64,) = sqlx::query_as(
            "select count(id) from uploads where mime_type like 'image/%' or mime_type like 'video/%'",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(row.0)
    }
}

// ── Perceptual hash (pHash / LSH) ──────────────────────────────────────────

#[cfg(feature = "media-compression")]
#[derive(Clone, FromRow)]
pub struct FilePhash {
    pub file: Vec<u8>,
    pub band0: i16,
    pub band1: i16,
    pub band2: i16,
    pub band3: i16,
}

#[cfg(feature = "media-compression")]
impl FilePhash {
    /// Hamming distance between this stored hash and `query` bands.
    pub fn hamming_distance(&self, query: &[i16; 4]) -> u32 {
        (self.band0 ^ query[0]).count_ones()
            + (self.band1 ^ query[1]).count_ones()
            + (self.band2 ^ query[2]).count_ones()
            + (self.band3 ^ query[3]).count_ones()
    }
}

/// Candidate row for banned pHash similarity check.
#[cfg(feature = "media-compression")]
#[derive(Clone, FromRow)]
struct BannedPHashCandidate {
    #[allow(dead_code)]
    pub id: Vec<u8>,
    pub band0: i16,
    pub band1: i16,
    pub band2: i16,
    pub band3: i16,
}

#[cfg(feature = "media-compression")]
impl BannedPHashCandidate {
    /// Hamming distance between this banned hash and `query` bands.
    pub fn hamming_distance(&self, query: &[i16; 4]) -> u32 {
        (self.band0 ^ query[0]).count_ones()
            + (self.band1 ^ query[1]).count_ones()
            + (self.band2 ^ query[2]).count_ones()
            + (self.band3 ^ query[3]).count_ones()
    }
}

/// Extract four 16-bit LSH bands from an 8-byte hash.
#[cfg(feature = "media-compression")]
fn hash_bands(hash: &[u8; 8]) -> [i16; 4] {
    [
        i16::from_be_bytes([hash[0], hash[1]]),
        i16::from_be_bytes([hash[2], hash[3]]),
        i16::from_be_bytes([hash[4], hash[5]]),
        i16::from_be_bytes([hash[6], hash[7]]),
    ]
}

#[cfg(feature = "media-compression")]
impl Database {
    /// Store a perceptual hash for a file.
    /// Uses `INSERT IGNORE` so calling this twice is safe.
    pub async fn upsert_phash(&self, file_id: &[u8], hash: &[u8; 8]) -> Result<(), Error> {
        let bands = hash_bands(hash);
        sqlx::query(
            "insert ignore into upload_phash(file, band0, band1, band2, band3) \
             values(?, ?, ?, ?, ?)",
        )
        .bind(file_id)
        .bind(bands[0])
        .bind(bands[1])
        .bind(bands[2])
        .bind(bands[3])
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Return image uploads that do not yet have a perceptual hash computed.
    pub async fn get_images_missing_phash(&self) -> Result<Vec<FileUpload>, Error> {
        sqlx::query_as(
            "select u.* from uploads u \
             where u.mime_type like 'image/%' \
             and u.banned = false \
             and not exists (select 1 from upload_phash p where p.file = u.id) \
             limit 100",
        )
        .fetch_all(&self.pool)
        .await
    }

    /// Count image uploads that do not yet have a perceptual hash computed.
    #[cfg(feature = "media-compression")]
    pub async fn count_images_missing_phash(&self) -> Result<i64, Error> {
        let row: (i64,) = sqlx::query_as(
            "select count(u.id) from uploads u \
             where u.mime_type like 'image/%' \
             and u.banned = false \
             and not exists (select 1 from upload_phash p where p.file = u.id)",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(row.0)
    }

    /// Count total (non-banned) image uploads.
    #[cfg(feature = "media-compression")]
    pub async fn count_images(&self) -> Result<i64, Error> {
        let row: (i64,) = sqlx::query_as(
            "select count(id) from uploads where mime_type like 'image/%' and banned = false",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(row.0)
    }

    /// Count labelable uploads not yet processed by `model_name`.
    #[cfg(feature = "labels")]
    pub async fn count_files_missing_labels(&self, model_name: &str) -> Result<i64, Error> {
        let row: (i64,) = sqlx::query_as(
            "select count(u.id) from uploads u \
             where (u.mime_type like 'image/%' or u.mime_type like 'video/%') \
             and not exists (select 1 from upload_labeled_by lb where lb.file = u.id and lb.model = ?)",
        )
        .bind(model_name)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.0)
    }

    /// Find files whose pHash is within `max_distance` Hamming bits of `query`,
    /// using LSH band matching as a pre-filter then exact Hamming verification.
    pub async fn find_similar_images(
        &self,
        query: &[u8; 8],
        max_distance: u32,
        exclude_file: Option<&[u8]>,
    ) -> Result<Vec<(Vec<u8>, u32)>, Error> {
        let bands = hash_bands(query);

        let mut qb = sqlx::QueryBuilder::new(
            "select file, band0, band1, band2, band3 from upload_phash where (band0 = ",
        );
        qb.push_bind(bands[0]);
        qb.push(" or band1 = ");
        qb.push_bind(bands[1]);
        qb.push(" or band2 = ");
        qb.push_bind(bands[2]);
        qb.push(" or band3 = ");
        qb.push_bind(bands[3]);
        qb.push(")");

        if let Some(ex) = exclude_file {
            qb.push(" and file != ");
            qb.push_bind(ex.to_vec());
        }

        let rows: Vec<FilePhash> = qb.build_query_as().fetch_all(&self.pool).await?;

        let mut results: Vec<(Vec<u8>, u32)> = rows
            .into_iter()
            .filter_map(|row| {
                let dist = row.hamming_distance(&bands);
                if dist <= max_distance {
                    Some((row.file, dist))
                } else {
                    None
                }
            })
            .collect();

        results.sort_by_key(|(_, d)| *d);
        Ok(results)
    }

    /// Retrieve the stored pHash for a single file, if present.
    pub async fn get_phash(&self, file_id: &[u8]) -> Result<Option<[u8; 8]>, Error> {
        let row: Option<FilePhash> = sqlx::query_as(
            "select file, band0, band1, band2, band3 from upload_phash where file = ?",
        )
        .bind(file_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| {
            let b0 = r.band0.to_be_bytes();
            let b1 = r.band1.to_be_bytes();
            let b2 = r.band2.to_be_bytes();
            let b3 = r.band3.to_be_bytes();
            [b0[0], b0[1], b1[0], b1[1], b2[0], b2[1], b3[0], b3[1]]
        }))
    }

    /// Returns true if any banned image has a pHash within `max_distance`
    /// Hamming bits of `query`.
    ///
    /// This prevents re-uploading content that is visually identical to
    /// admin-banned images, even when the SHA-256 hash differs due to
    /// compression, cropping, or minor edits.
    pub async fn is_file_similar_to_banned(
        &self,
        query: &[u8; 8],
        max_distance: u32,
    ) -> Result<bool, Error> {
        let bands = hash_bands(query);

        // Use LSH band matching to find banned candidates efficiently
        let mut qb = sqlx::QueryBuilder::new(
            "select u.id, up.band0, up.band1, up.band2, up.band3 from uploads u \
             join upload_phash up on up.file = u.id \
             where u.banned = 1 \
             and (up.band0 = ",
        );
        qb.push_bind(bands[0]);
        qb.push(" or up.band1 = ");
        qb.push_bind(bands[1]);
        qb.push(" or up.band2 = ");
        qb.push_bind(bands[2]);
        qb.push(" or up.band3 = ");
        qb.push_bind(bands[3]);
        qb.push(")");

        let rows: Vec<BannedPHashCandidate> = qb.build_query_as().fetch_all(&self.pool).await?;

        // Verify exact Hamming distance on candidates
        Ok(rows.into_iter().any(|row| row.hamming_distance(&bands) <= max_distance))
    }
}

#[cfg(feature = "payments")]
impl Database {
    pub async fn insert_payment(&self, payment: &Payment) -> Result<(), Error> {
        sqlx::query("insert into payments(payment_hash,user_id,amount,days_value,size_value,rate) values(?,?,?,?,?,?)")
            .bind(&payment.payment_hash)
            .bind(payment.user_id)
            .bind(payment.amount)
            .bind(payment.days_value)
            .bind(payment.size_value)
            .bind(payment.rate)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn get_payment(&self, payment_hash: &Vec<u8>) -> Result<Option<Payment>, Error> {
        sqlx::query_as("select * from payments where payment_hash = ?")
            .bind(payment_hash)
            .fetch_optional(&self.pool)
            .await
    }

    pub async fn get_user_payments(&self, uid: u64) -> Result<Vec<Payment>, Error> {
        sqlx::query_as("select * from payments where user_id = ?")
            .bind(uid)
            .fetch_all(&self.pool)
            .await
    }

    pub async fn complete_payment(&self, payment: &Payment) -> Result<bool, Error> {
        let mut tx = self.pool.begin().await?;

        let updated = sqlx::query(
            "update payments set is_paid = true, settle_index = ? where payment_hash = ? and is_paid = false",
        )
        .bind(payment.settle_index)
        .bind(&payment.payment_hash)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            tx.rollback().await?;
            return Ok(false);
        }

        // Calculate time extension based on fractional quota value
        // If user upgrades from 5GB to 10GB, their remaining time gets halved
        // If user pays for 1GB on a 5GB plan, they get 1/5 of the normal time
        let current_user: User = sqlx::query_as("select * from users where id = ? for update")
            .bind(payment.user_id)
            .fetch_one(&mut *tx)
            .await?;

        if let Some(paid_until) = current_user.paid_until {
            if paid_until > chrono::Utc::now() {
                // User has active subscription - calculate fractional time extension
                let time_fraction = if current_user.paid_size > 0 {
                    payment.size_value as f64 / current_user.paid_size as f64
                } else {
                    1.0 // If no existing quota, treat as 100%
                };

                let adjusted_days = (payment.days_value as f64 * time_fraction) as u64;

                // Extend subscription time and upgrade quota if larger
                let new_quota_size = std::cmp::max(current_user.paid_size, payment.size_value);

                sqlx::query("update users set paid_until = TIMESTAMPADD(DAY, ?, paid_until), paid_size = ? where id = ?")
                    .bind(adjusted_days)
                    .bind(new_quota_size)
                    .bind(payment.user_id)
                    .execute(&mut *tx)
                    .await?;
            } else {
                // Expired subscription - set new quota and time
                sqlx::query("update users set paid_until = TIMESTAMPADD(DAY, ?, current_timestamp), paid_size = ? where id = ?")
                    .bind(payment.days_value)
                    .bind(payment.size_value)
                    .bind(payment.user_id)
                    .execute(&mut *tx)
                    .await?;
            }
        } else {
            // No existing subscription - set new quota
            sqlx::query("update users set paid_until = TIMESTAMPADD(DAY, ?, current_timestamp), paid_size = ? where id = ?")
                .bind(payment.days_value)
                .bind(payment.size_value)
                .bind(payment.user_id)
                .execute(&mut *tx)
                .await?;
        }

        tx.commit().await?;

        Ok(true)
    }

    pub async fn get_unpaid_payments_since(&self, days: u64) -> Result<Vec<Payment>, Error> {
        sqlx::query_as(
            "select * from payments where is_paid = false and created > current_timestamp - interval ? day order by created",
        )
        .bind(days)
        .fetch_all(&self.pool)
        .await
    }

    /// Check if user has sufficient quota for an upload
    pub async fn check_user_quota(
        &self,
        pubkey: &Vec<u8>,
        upload_size: u64,
        free_quota_bytes: u64,
    ) -> Result<bool, Error> {
        // Get or create user
        let user_id = self.upsert_user(pubkey).await?;

        // Get user's current storage usage
        let user_stats = self.get_user_stats(user_id).await.unwrap_or(UserStats {
            file_count: 0,
            total_size: 0,
        });

        // Get user's paid quota
        let user = self.get_user(pubkey).await?;
        let (paid_size, paid_until) = (user.paid_size, user.paid_until);

        // Calculate total available quota
        let mut available_quota = free_quota_bytes;

        // Add paid quota if still valid
        if let Some(paid_until) = paid_until
            && paid_until > chrono::Utc::now()
        {
            available_quota += paid_size;
        }

        // Check if upload would exceed quota
        Ok(user_stats.total_size + upload_size <= available_quota)
    }
}

// ── File access statistics ──────────────────────────────────────────────────

impl Database {
    /// Upsert a file stats snapshot into the `file_stats` table.
    ///
    /// If a row already exists for the file, `last_accessed` is updated to the
    /// maximum of the stored and incoming value, and `egress_bytes` is
    /// incremented by the snapshot's value.
    pub async fn upsert_file_stats(&self, snap: &FileStatSnapshot) -> Result<(), Error> {
        sqlx::query(
            "insert into file_stats(file, last_accessed, egress_bytes) \
             values(?, ?, ?) \
             on duplicate key update \
               last_accessed  = greatest(coalesce(last_accessed, values(last_accessed)), values(last_accessed)), \
               egress_bytes   = egress_bytes + values(egress_bytes)",
        )
        .bind(&snap.file_id)
        .bind(snap.last_accessed)
        .bind(snap.egress_bytes)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Fetch persisted stats for a single file from the `file_stats` table.
    ///
    /// Returns `None` when no row exists (file has never been accessed).
    pub async fn get_file_stats(&self, file_id: &Vec<u8>) -> Result<Option<FileStats>, Error> {
        sqlx::query_as("select last_accessed, egress_bytes from file_stats where file = ?")
            .bind(file_id)
            .fetch_optional(&self.pool)
            .await
    }

    /// Return IDs of files that have had no downloads since `cutoff`.
    ///
    /// A file qualifies when **either**:
    /// - it has never been downloaded (no row in `file_stats`), **or**
    /// - its `last_accessed` timestamp is older than `cutoff`.
    ///
    /// Files whose `created` timestamp is newer than `cutoff` are excluded so
    /// that recently uploaded files are given a grace period equal to the same
    /// window before they can be deleted.
    ///
    /// At most `limit` IDs are returned per call so callers can process work
    /// in bounded batches.
    pub async fn get_unaccessed_files(
        &self,
        cutoff: DateTime<Utc>,
        limit: u32,
    ) -> Result<Vec<Vec<u8>>, Error> {
        let rows: Vec<(Vec<u8>,)> = sqlx::query_as(
            "select u.id from uploads u \
             left join file_stats fs on fs.file = u.id \
             where u.banned = false \
             and u.created < ? \
             and (fs.last_accessed is null or fs.last_accessed < ?) \
             limit ?",
        )
        .bind(cutoff)
        .bind(cutoff)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(id,)| id).collect())
    }

    /// Return IDs of files whose `created` timestamp is older than `cutoff`,
    /// regardless of download activity (hard retention limit).
    ///
    /// Banned files are excluded — they are kept as tombstones intentionally.
    /// At most `limit` IDs are returned per call.
    pub async fn get_files_older_than(
        &self,
        cutoff: DateTime<Utc>,
        limit: u32,
    ) -> Result<Vec<Vec<u8>>, Error> {
        let rows: Vec<(Vec<u8>,)> = sqlx::query_as(
            "select id from uploads \
             where banned = false \
             and created < ? \
             limit ?",
        )
        .bind(cutoff)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(id,)| id).collect())
    }

    /// Return IDs of files with zero egress bytes (never downloaded) older than `cutoff`.
    ///
    /// A file qualifies when it has `egress_bytes = 0` in the `file_stats` table
    /// OR has no stats row (never accessed), AND its `created` timestamp is older
    /// than `cutoff`.
    ///
    /// Banned files are excluded. At most `limit` IDs are returned per call.
    pub async fn get_files_with_zero_egress(
        &self,
        cutoff: DateTime<Utc>,
        limit: u32,
    ) -> Result<Vec<Vec<u8>>, Error> {
        let rows: Vec<(Vec<u8>,)> = sqlx::query_as(
            "select u.id from uploads u \
             left join file_stats fs on fs.file = u.id \
             where u.banned = false \
             and u.created < ? \
             and (fs.egress_bytes is null or fs.egress_bytes = 0) \
             limit ?",
        )
        .bind(cutoff)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(id,)| id).collect())
    }

    pub async fn get_few_upload_non_media_files(
        &self,
        max_files: u64,
        created_before: DateTime<Utc>,
        now: DateTime<Utc>,
        limit: u32,
    ) -> Result<Vec<Vec<u8>>, Error> {
        let rows: Vec<(Vec<u8>,)> = sqlx::query_as(
            "select u.id from uploads u \
             where u.banned = false \
             and u.created < ? \
             and u.mime_type not like 'image/%' \
             and u.mime_type not like 'video/%' \
             and u.mime_type not like 'audio/%' \
             and (select count(*) from user_uploads o where o.file = u.id) > 0 \
             and (select count(*) from user_uploads o \
                  join users usr on usr.id = o.user_id \
                  where o.file = u.id \
                  and (usr.is_admin = 1 or usr.paid_until > ? \
                       or (select count(*) from user_uploads c where c.user_id = o.user_id) >= ?)) = 0 \
             order by u.created asc \
             limit ?",
        )
        .bind(created_before)
        .bind(now)
        .bind(max_files)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(id,)| id).collect())
    }

    pub async fn get_upload_downloads_page(
        &self,
        after: Option<&[u8]>,
        limit: u32,
    ) -> Result<Vec<UploadDownloads>, Error> {
        sqlx::query_as(
            "select u.id, u.size, u.created, cast(coalesce(fs.egress_bytes, 0) as unsigned) as egress_bytes \
             from uploads u \
             left join file_stats fs on fs.file = u.id \
             where u.banned = false and u.id > ? \
             order by u.id \
             limit ?",
        )
        .bind(after.unwrap_or(&[]))
        .bind(limit)
        .fetch_all(&self.pool)
        .await
    }

    pub async fn get_upload_sizes_page(
        &self,
        after: Option<&[u8]>,
        limit: u32,
    ) -> Result<Vec<(Vec<u8>, u64)>, Error> {
        sqlx::query_as("select id, size from uploads where id > ? order by id limit ?")
            .bind(after.unwrap_or(&[]))
            .bind(limit)
            .fetch_all(&self.pool)
            .await
    }

    /// Fetch persisted stats for a batch of files.
    ///
    /// Returns a map keyed by file id.  Files with no stats row are absent
    /// from the map; callers should treat a missing entry as all-zero stats.
    pub async fn get_file_stats_batch(
        &self,
        file_ids: &[&[u8]],
    ) -> Result<std::collections::HashMap<Vec<u8>, FileStats>, Error> {
        use std::collections::HashMap;
        if file_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut qb = QueryBuilder::new(
            "select file, last_accessed, egress_bytes from file_stats where file in (",
        );
        let mut sep = qb.separated(", ");
        for id in file_ids {
            sep.push_bind(*id);
        }
        sep.push_unseparated(")");

        #[derive(sqlx::FromRow)]
        struct Row {
            file: Vec<u8>,
            last_accessed: Option<chrono::DateTime<chrono::Utc>>,
            egress_bytes: u64,
        }

        let rows: Vec<Row> = qb.build_query_as().fetch_all(&self.pool).await?;
        Ok(rows
            .into_iter()
            .map(|r| {
                (
                    r.file,
                    FileStats {
                        last_accessed: r.last_accessed,
                        egress_bytes: r.egress_bytes,
                    },
                )
            })
            .collect())
    }
}

#[cfg(all(test, feature = "labels"))]
mod tests {
    use super::*;

    fn make_label(label: &str) -> FileLabel {
        FileLabel::new(label.to_string(), "vit224".to_string())
    }

    #[test]
    fn test_review_state_combination_is_order_independent() {
        let labels = vec![make_label("Beach"), make_label("Dog")];
        for term in ["beach+dog", "dog+beach", " Dog + beach "] {
            let terms = vec![term.to_string()];
            assert_eq!(
                Database::review_state_for_labels(&labels, &terms),
                ReviewState::LabelFlagged
            );
        }
        let terms = vec!["beach+cat".to_string()];
        assert_eq!(
            Database::review_state_for_labels(&labels, &terms),
            ReviewState::None
        );
    }

    #[test]
    fn test_canonical_term_sorts_and_dedupes() {
        assert_eq!(Database::canonical_term(" Dog + beach+DOG "), "beach+dog");
        assert_eq!(Database::canonical_term("gore"), "gore");
    }

    #[test]
    fn test_review_state_no_labels_no_terms() {
        let state = Database::review_state_for_labels(&[], &[]);
        assert_eq!(state, ReviewState::None);
    }

    #[test]
    fn test_review_state_labels_but_no_terms() {
        let labels = vec![make_label("cat"), make_label("dog")];
        let state = Database::review_state_for_labels(&labels, &[]);
        assert_eq!(state, ReviewState::None);
    }

    #[test]
    fn test_review_state_no_labels_with_terms() {
        let terms = vec!["nsfw".to_string(), "violence".to_string()];
        let state = Database::review_state_for_labels(&[], &terms);
        assert_eq!(state, ReviewState::None);
    }

    #[test]
    fn test_review_state_exact_match() {
        let labels = vec![make_label("nsfw")];
        let terms = vec!["nsfw".to_string()];
        let state = Database::review_state_for_labels(&labels, &terms);
        assert_eq!(state, ReviewState::LabelFlagged);
    }

    #[test]
    fn test_review_state_substring_match() {
        let labels = vec![make_label("explicit_nsfw_content")];
        let terms = vec!["nsfw".to_string()];
        let state = Database::review_state_for_labels(&labels, &terms);
        assert_eq!(state, ReviewState::LabelFlagged);
    }

    #[test]
    fn test_review_state_case_insensitive_label() {
        let labels = vec![make_label("NSFW")];
        let terms = vec!["nsfw".to_string()];
        let state = Database::review_state_for_labels(&labels, &terms);
        assert_eq!(state, ReviewState::LabelFlagged);
    }

    #[test]
    fn test_review_state_case_insensitive_term() {
        let labels = vec![make_label("nsfw")];
        let terms = vec!["NSFW".to_string()];
        let state = Database::review_state_for_labels(&labels, &terms);
        assert_eq!(state, ReviewState::LabelFlagged);
    }

    #[test]
    fn test_review_state_no_match() {
        let labels = vec![make_label("cat"), make_label("landscape")];
        let terms = vec!["nsfw".to_string(), "violence".to_string()];
        let state = Database::review_state_for_labels(&labels, &terms);
        assert_eq!(state, ReviewState::None);
    }

    #[test]
    fn test_review_state_multiple_labels_one_matches() {
        let labels = vec![
            make_label("cat"),
            make_label("nudity"),
            make_label("landscape"),
        ];
        let terms = vec!["nudity".to_string()];
        let state = Database::review_state_for_labels(&labels, &terms);
        assert_eq!(state, ReviewState::LabelFlagged);
    }

    #[test]
    fn test_review_state_default_is_none() {
        assert_eq!(ReviewState::default(), ReviewState::None);
    }
}

#[cfg(test)]
mod file_cache_tests {
    use super::*;

    fn offline_db() -> Database {
        Database::from_pool(
            sqlx::mysql::MySqlPoolOptions::new()
                .acquire_timeout(Duration::from_millis(200))
                .connect_lazy("mysql://nobody:nothing@127.0.0.1:1/none")
                .unwrap(),
        )
    }

    fn upload(id: u8) -> FileUpload {
        FileUpload {
            id: vec![id; 32],
            size: 7,
            mime_type: "text/plain".to_string(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn cached_hit_skips_database() {
        let db = offline_db();
        let f = upload(1);
        db.file_cache
            .insert(f.id.clone(), (Instant::now(), Some(f.clone())));
        let got = db.get_file_cached(&f.id).await.unwrap().unwrap();
        assert_eq!(got.size, 7);
    }

    #[tokio::test]
    async fn cached_miss_skips_database() {
        let db = offline_db();
        let id = vec![2u8; 32];
        db.file_cache.insert(id.clone(), (Instant::now(), None));
        assert!(db.get_file_cached(&id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn expired_entry_goes_to_database() {
        let db = offline_db();
        let f = upload(3);
        let old = Instant::now() - FILE_CACHE_TTL - Duration::from_secs(1);
        db.file_cache.insert(f.id.clone(), (old, Some(f.clone())));
        assert!(db.get_file_cached(&f.id).await.is_err());
    }

    #[tokio::test]
    async fn body_cache_returns_the_bytes_it_was_given() {
        let db = offline_db();
        db.remember_body(&[5u8; 32], Bytes::from_static(b"hello"));
        assert_eq!(
            db.cached_body(&[5u8; 32]).unwrap(),
            Bytes::from_static(b"hello")
        );
        assert!(db.cached_body(&[6u8; 32]).is_none());
    }

    #[tokio::test]
    async fn expired_body_is_not_served() {
        let db = offline_db();
        let old = Instant::now() - FILE_CACHE_TTL - Duration::from_secs(1);
        db.body_cache
            .insert(vec![7u8; 32], (old, Bytes::from_static(b"stale")));
        assert!(db.cached_body(&[7u8; 32]).is_none());
    }

    #[tokio::test]
    async fn forgetting_a_file_drops_its_body_and_its_byte_count() {
        let db = offline_db();
        db.remember_body(&[8u8; 32], Bytes::from(vec![0u8; 1000]));
        assert_eq!(db.body_cache_bytes.load(Ordering::Relaxed), 1000);
        db.forget_files([[8u8; 32].as_slice()]);
        assert!(db.cached_body(&[8u8; 32]).is_none());
        assert_eq!(db.body_cache_bytes.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn replacing_a_body_does_not_double_count_it() {
        let db = offline_db();
        db.remember_body(&[9u8; 32], Bytes::from(vec![0u8; 400]));
        db.remember_body(&[9u8; 32], Bytes::from(vec![0u8; 300]));
        assert_eq!(db.body_cache_bytes.load(Ordering::Relaxed), 300);
    }

    #[tokio::test]
    async fn blobs_over_the_limit_are_not_cached() {
        let db = offline_db();
        db.remember_body(&[1u8; 32], Bytes::from(vec![0u8; BODY_CACHE_MAX_BLOB + 1]));
        assert!(db.cached_body(&[1u8; 32]).is_none());
    }

    #[tokio::test]
    async fn the_body_cache_is_cleared_instead_of_growing_past_its_budget() {
        let db = offline_db();
        let chunk = BODY_CACHE_MAX_BLOB;
        let count = BODY_CACHE_MAX_BYTES / chunk + 2;
        for i in 0..count {
            let mut id = vec![0u8; 32];
            id[..8].copy_from_slice(&(i as u64).to_be_bytes());
            db.remember_body(&id, Bytes::from(vec![0u8; chunk]));
        }
        assert!(db.body_cache_bytes.load(Ordering::Relaxed) <= BODY_CACHE_MAX_BYTES);
    }

    #[tokio::test]
    async fn a_known_user_id_skips_the_database() {
        let db = offline_db();
        db.user_ids.insert(vec![3u8; 32], 42);
        assert_eq!(db.upsert_user(&vec![3u8; 32]).await.unwrap(), 42);
    }

    #[tokio::test]
    async fn an_unknown_user_goes_to_the_database_and_is_not_cached_on_error() {
        let db = offline_db();
        assert!(db.upsert_user(&vec![4u8; 32]).await.is_err());
        assert!(db.user_ids.get(&vec![4u8; 32]).is_none());
    }

    #[tokio::test]
    async fn forget_files_evicts_entries() {
        let db = offline_db();
        let f = upload(4);
        db.file_cache
            .insert(f.id.clone(), (Instant::now(), Some(f.clone())));
        db.forget_files([f.id.as_slice()]);
        assert!(db.get_file_cached(&f.id).await.is_err());
    }
}

#[cfg(test)]
mod user_list_tests {
    use super::*;

    async fn test_db() -> Database {
        let url = std::env::var("ROUTE96_TEST_DATABASE")
            .expect("set ROUTE96_TEST_DATABASE=mysql://root:root@127.0.0.1:3399");
        let name = format!("r96_users_{}", uuid::Uuid::new_v4().simple());
        let admin = Database::new(&url).await.unwrap();
        admin
            .pool
            .execute(format!("create database {}", name).as_str())
            .await
            .unwrap();
        let db = Database::new(&format!("{}/{}", url, name)).await.unwrap();
        db.migrate().await.unwrap();
        db
    }

    async fn add(db: &Database, id: u8, size: u64, user: u64) {
        let upload = FileUpload {
            id: vec![id; 32],
            size,
            mime_type: "image/png".to_string(),
            created: Utc::now(),
            ..Default::default()
        };
        db.add_file(&upload, Some(user)).await.unwrap();
    }

    #[cfg(feature = "labels")]
    #[tokio::test]
    #[ignore = "needs ROUTE96_TEST_DATABASE"]
    async fn label_filter_accepts_combinations() {
        let db = test_db().await;
        let user = db.upsert_user(&vec![1u8; 32]).await.unwrap();
        for id in [20u8, 21, 22] {
            add(&db, id, 1, user).await;
        }
        let label = |l: &str| FileLabel::new(l.to_string(), "m".to_string());
        for (id, labels) in [(20u8, vec!["Beach", "Dog"]), (21, vec!["Beach"]), (22, vec!["Dog", "Cat"])] {
            for l in labels {
                db.add_file_label(&[id; 32], &label(l)).await.unwrap();
            }
        }
        let find = |q: &'static str| {
            let db = db.clone();
            async move {
                db.list_all_files(0, 10, None, Some(q.to_string()), FileStatSort::Created, SortOrder::Desc)
                    .await
                    .unwrap()
                    .1
            }
        };
        assert_eq!(find("beach").await, 2);
        assert_eq!(find("beach+dog").await, 1);
        assert_eq!(find(" dog + cat ").await, 1);
        assert_eq!(find("beach+cat").await, 0);
        assert_eq!(find("dog+beach").await, find("beach+dog").await);
        assert_eq!(find("cat+dog").await, find("dog+cat").await);
    }

    #[tokio::test]
    #[ignore = "needs ROUTE96_TEST_DATABASE"]
    async fn list_users_sorts_and_filters() {
        let db = test_db().await;
        let big = db.upsert_user(&vec![1u8; 32]).await.unwrap();
        let small = db.upsert_user(&vec![2u8; 32]).await.unwrap();
        let _idle = db.upsert_user(&vec![3u8; 32]).await.unwrap();
        add(&db, 10, 500, big).await;
        add(&db, 11, 700, big).await;
        add(&db, 12, 5, small).await;
        db.ban_user(&vec![2u8; 32], None).await.unwrap();
        sqlx::query("update users set paid_until = date_add(current_timestamp, interval 5 day) where id = ?")
            .bind(small)
            .execute(&db.pool)
            .await
            .unwrap();

        db.refresh_user_usage().await.unwrap();

        let (users, total) = db
            .list_users(UserSort::Size, SortOrder::Desc, false, false, 0, 10)
            .await
            .unwrap();
        assert_eq!(total, 2);
        assert_eq!(users[0].pubkey, vec![1u8; 32]);
        assert_eq!(users[0].file_count, 2);
        assert_eq!(users[0].total_size, 1200);
        assert_eq!(users[1].total_size, 5);

        sqlx::query("insert into file_stats(file, egress_bytes) values(?, 10), (?, 600)")
            .bind(vec![12u8; 32])
            .bind(vec![10u8; 32])
            .execute(&db.pool)
            .await
            .unwrap();
        db.refresh_user_usage().await.unwrap();
        let (users, _) = db
            .list_users(UserSort::Ratio, SortOrder::Desc, false, false, 0, 10)
            .await
            .unwrap();
        assert_eq!(users[0].pubkey, vec![2u8; 32]);
        assert_eq!(users[0].traffic_ratio, Some(2.0));
        assert_eq!(users[1].traffic_ratio, Some(0.5));
        let (users, _) = db
            .list_users(UserSort::Ratio, SortOrder::Asc, false, false, 0, 10)
            .await
            .unwrap();
        assert_eq!(users[0].pubkey, vec![1u8; 32]);

        let (users, _) = db
            .list_users(UserSort::Uploads, SortOrder::Asc, false, false, 0, 10)
            .await
            .unwrap();
        assert_eq!(users[0].file_count, 1);
        assert_eq!(users[1].file_count, 2);

        let (users, total) = db
            .list_users(UserSort::Created, SortOrder::Desc, false, false, 0, 10)
            .await
            .unwrap();
        assert_eq!((users.len(), total), (3, 3));
        assert!(users.iter().any(|u| u.file_count == 0));

        let (users, total) = db
            .list_users(UserSort::Created, SortOrder::Desc, true, false, 0, 10)
            .await
            .unwrap();
        assert_eq!((users.len(), total), (1, 1));
        assert_eq!(users[0].pubkey, vec![2u8; 32]);

        let (users, total) = db
            .list_users(UserSort::LastUpload, SortOrder::Desc, false, true, 0, 10)
            .await
            .unwrap();
        assert_eq!((users.len(), total), (1, 1));
        assert!(users[0].paid_until.is_some());
        assert!(users[0].last_upload.is_some());
    }
}

#[cfg(test)]
pub(crate) mod strict_mode_tests {
    use super::*;
    use sqlx::mysql::{MySqlConnectOptions, MySqlPoolOptions};
    use std::str::FromStr;

    const STRICT: &str = "STRICT_TRANS_TABLES,ERROR_FOR_DIVISION_BY_ZERO,NO_AUTO_CREATE_USER,NO_ENGINE_SUBSTITUTION";

    pub(crate) async fn strict_db() -> Database {
        let url = std::env::var("ROUTE96_TEST_DATABASE")
            .expect("set ROUTE96_TEST_DATABASE=mysql://root:root@127.0.0.1:3399");
        let name = format!("r96_strict_{}", uuid::Uuid::new_v4().simple());
        let admin = Database::new(&url).await.unwrap();
        admin
            .pool
            .execute(format!("create database {}", name).as_str())
            .await
            .unwrap();
        let opts = MySqlConnectOptions::from_str(&format!("{}/{}", url, name))
            .unwrap()
            .pipes_as_concat(false)
            .no_engine_substitution(false);
        let pool = MySqlPoolOptions::new()
            .max_connections(4)
            .after_connect(|conn, _| {
                Box::pin(async move {
                    conn.execute(format!("set session sql_mode = '{}'", STRICT).as_str())
                        .await?;
                    Ok(())
                })
            })
            .connect_with(opts)
            .await
            .unwrap();
        let db = Database::from_pool(pool);
        let mode: String = sqlx::query_scalar("select @@session.sql_mode")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert!(mode.contains("STRICT_TRANS_TABLES"), "sql_mode {mode}");
        db
    }

    async fn paid_size(db: &Database, pk: u8) -> u64 {
        sqlx::query_scalar("select paid_size from users where pubkey = ?")
            .bind(vec![pk; 32])
            .fetch_one(&db.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    #[ignore = "needs ROUTE96_TEST_DATABASE"]
    async fn first_admin_setup_works_in_strict_mode() {
        let db = strict_db().await;
        db.migrate().await.unwrap();
        let pk = vec![7u8; 32];
        let (id, is_admin) = db.upsert_first_admin(&pk).await.unwrap();
        assert!(is_admin);
        let (again, still_admin) = db.upsert_first_admin(&pk).await.unwrap();
        assert_eq!(again, id);
        assert!(still_admin);
        let (_, other_admin) = db.upsert_first_admin(&vec![8u8; 32]).await.unwrap();
        assert!(!other_admin);
        let user = db.get_user(&pk).await.unwrap();
        assert!(user.is_admin);
        assert_eq!(paid_size(&db, 7).await, 0);
        db.config_set("public_url", "https://example.com").await.unwrap();
        db.config_set("public_url", "https://example.org").await.unwrap();
        assert!(
            db.config_list()
                .await
                .unwrap()
                .contains(&("public_url".to_string(), "https://example.org".to_string()))
        );
    }

    #[tokio::test]
    #[ignore = "needs ROUTE96_TEST_DATABASE"]
    async fn first_admin_setup_promotes_existing_user_in_strict_mode() {
        let db = strict_db().await;
        db.migrate().await.unwrap();
        let pk = vec![9u8; 32];
        let id = db.upsert_user(&pk).await.unwrap();
        let (admin_id, is_admin) = db.upsert_first_admin(&pk).await.unwrap();
        assert_eq!(admin_id, id);
        assert!(is_admin);
    }

    #[tokio::test]
    #[ignore = "needs ROUTE96_TEST_DATABASE"]
    async fn migrating_database_with_users_keeps_rows() {
        let db = strict_db().await;
        let full = sqlx::migrate!("./migrations/");
        let mut old = sqlx::migrate!("./migrations/");
        old.migrations = full
            .migrations
            .iter()
            .filter(|m| m.version < 20261118000000)
            .cloned()
            .collect::<Vec<_>>()
            .into();
        old.run(&db.pool).await.unwrap();
        sqlx::query("insert into users(pubkey, is_admin, paid_size) values(?, 1, 500), (?, 0, 0)")
            .bind(vec![1u8; 32])
            .bind(vec![2u8; 32])
            .execute(&db.pool)
            .await
            .unwrap();
        full.run(&db.pool).await.unwrap();
        let admin = db.get_user(&vec![1u8; 32]).await.unwrap();
        assert!(admin.is_admin);
        assert_eq!(paid_size(&db, 1).await, 500);
        assert_eq!(paid_size(&db, 2).await, 0);
        let (_, is_admin) = db.upsert_first_admin(&vec![3u8; 32]).await.unwrap();
        assert!(!is_admin);
        assert_eq!(paid_size(&db, 3).await, 0);
    }
}
