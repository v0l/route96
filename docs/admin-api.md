# Route96 Admin API

All admin endpoints require a valid [NIP-98](https://github.com/nostr-protocol/nips/blob/master/98.md) `Authorization` header signed by a pubkey that has `is_admin = true` in the database.

---

## Self

### `GET /admin/self`

Returns info and storage stats for the authenticated admin user.

**Response**

```json
{
  "status": "success",
  "data": {
    "is_admin": true,
    "file_count": 42,
    "total_size": 104857600
  }
}
```

---

## User Files

### `GET /user/files`

List the authenticated user's own files with full metadata and download statistics. This is the rich alternative to the basic NIP-96 file list.

**Authentication:** [Blossom](https://github.com/hzrd149/blossom) — `Authorization: Nostr <base64>` header containing a signed kind `24242` event with `t: list` and a valid `expiration` tag.

**Query parameters**

| Parameter   | Type   | Default   | Description                                                |
| ----------- | ------ | --------- | ---------------------------------------------------------- |
| `page`      | int    | `0`       | Page number (zero-based)                                   |
| `count`     | int    | `50`      | Results per page (max 5000)                                |
| `mime_type` | string | —         | Filter by MIME type substring                              |
| `label`     | string | —         | Files with labels containing this substring; `a+b` requires both, in any order (`b+a` is the same) |
| `sort`      | string | `created` | Sort column: `created`, `egress_bytes`, or `last_accessed` |
| `order`     | string | `desc`    | Sort direction: `desc` or `asc`                            |

When `sort` is `egress_bytes` or `last_accessed`, only files that have been accessed at least once are included (inner join on `file_stats`).

**Response**

```json
{
  "status": "success",
  "data": {
    "count": 2,
    "page": 0,
    "total": 42,
    "files": [
      {
        "created_at": 1700000000,
        "content": "photo.jpg",
        "tags": [
          ["url", "https://example.com/abc123.jpg"],
          ["x", "abc123..."],
          ["m", "image/jpeg"],
          ["size", "204800"],
          ["thumb", "https://example.com/thumb/abc123.webp"],
          ["blurhash", "LEHV6nWB2yk8pyo0adR*.7kCMdnj"],
          ["dim", "1920x1080"]
        ],
        "stats": {
          "last_accessed": "2026-03-11T12:00:00Z",
          "egress_bytes": 1048576
        }
      }
    ]
  }
}
```

Each file in `files` is a NIP-94 event with an extra `stats` field:

- `stats.egress_bytes` — total bytes served for this file (0 if never downloaded)
- `stats.last_accessed` — ISO 8601 timestamp of the most recent download, or `null`

---

## Files

### `GET /admin/files`

List all files (excluding banned).

**Query parameters**

| Parameter   | Type   | Default   | Description                                                |
| ----------- | ------ | --------- | ---------------------------------------------------------- |
| `page`      | int    | `0`       | Page number (zero-based)                                   |
| `count`     | int    | `50`      | Results per page (max 5000)                                |
| `mime_type` | string | —         | Filter by MIME type substring                              |
| `label`     | string | —         | Files with labels containing this substring; `a+b` requires both, in any order (`b+a` is the same) |
| `sort`      | string | `created` | Sort column: `created`, `egress_bytes`, or `last_accessed` |
| `order`     | string | `desc`    | Sort direction: `desc` or `asc`                            |

When `sort` is `egress_bytes` or `last_accessed`, only files that have been accessed at least once are included (inner join on `file_stats`).

**Response**

```json
{
  "status": "success",
  "data": {
    "count": 10,
    "page": 0,
    "total": 42,
    "files": [
      {
        "url": "https://example.com/abc123...",
        "x": "abc123...",
        "m": "image/jpeg",
        "size": "204800",
        "uploader": ["pubkey_hex"],
        "stats": {
          "last_accessed": "2026-03-11T12:00:00Z",
          "egress_bytes": 1048576
        }
      }
    ]
  }
}
```

Each file in `files` is a NIP-94 event with two extra fields:

- `uploader` — list of hex pubkeys that own the file
- `stats` — access statistics; `last_accessed` is `null` and `egress_bytes` is `0` for files that have never been served

---

### `GET /admin/files/{sha256}/stats`

Return persisted access statistics for a single file.

**Response**

```json
{
  "status": "success",
  "data": {
    "last_accessed": "2026-03-11T12:00:00Z",
    "egress_bytes": 1048576
  }
}
```

`last_accessed` is `null` and `egress_bytes` is `0` when the file has never been served.

---

## Moderation Queue

### `GET /admin/files/review`

List files pending moderation review — those with `review_state` of `LabelFlagged` (1) or `Reported` (2), oldest first.

**Query parameters**

| Parameter | Type | Default | Description                 |
| --------- | ---- | ------- | --------------------------- |
| `page`    | int  | `0`     | Page number (zero-based)    |
| `count`   | int  | `50`    | Results per page (max 5000) |

**Response** — same shape as `GET /admin/files`, including `stats` on each file.

---

### `PATCH /admin/files/review`

Mark one or more files as reviewed, clearing the moderation flag (`review_state → Reviewed`). The files remain accessible.

**Request body**

```json
{ "ids": ["abc123...", "def456..."] }
```

**Response**

```json
{ "status": "success" }
```

---

### `DELETE /admin/files/review`

Permanently ban one or more files. Physical files are removed from disk, all ownership records are deleted, and the database rows are kept as tombstones so the same hashes cannot be re-uploaded.

**Request body**

```json
{ "ids": ["abc123...", "def456..."] }
```

**Response**

```json
{ "status": "success" }
```

---

## Similar Images

### `GET /admin/files/{sha256}/similar`

Find visually similar images using perceptual hashing (pHash + LSH). Requires the `media-compression` feature.

Perceptual hashes are computed at upload time for new images. A background worker also backfills hashes for any images that were uploaded before the feature was enabled. This endpoint finds candidates that share at least one LSH band with the queried file, then verifies exact Hamming distance.

**Query parameters**

| Parameter  | Type | Default | Description                                          |
| ---------- | ---- | ------- | ---------------------------------------------------- |
| `distance` | int  | `10`    | Maximum Hamming distance (0 = exact match, 64 = max) |

**Response**

```json
{
  "status": "success",
  "data": [
    {
      "url": "https://example.com/abc123...",
      "ox": "abc123...",
      "size": 204800,
      "mime_type": "image/jpeg",
      "distance": 3
    }
  ]
}
```

Each result is a NIP-94 event with an additional `distance` field indicating how many bits differ from the queried image's hash. Results are sorted by distance (most similar first).

Returns an error if the queried file does not yet have a perceptual hash computed.

---

## Reports

### `GET /admin/reports`

List unreviewed user-submitted content reports.

**Query parameters**

| Parameter | Type | Default | Description                 |
| --------- | ---- | ------- | --------------------------- |
| `page`    | int  | `0`     | Page number (zero-based)    |
| `count`   | int  | `50`    | Results per page (max 5000) |

**Response**

```json
{
  "status": "success",
  "data": {
    "count": 2,
    "page": 0,
    "total": 2,
    "files": [
      {
        "id": 1,
        "file_id": "abc123...",
        "reporter_id": 99,
        "event_json": "{ ... }",
        "created": "2026-01-01T00:00:00Z",
        "reviewed": false
      }
    ]
  }
}
```

---

### `DELETE /admin/reports`

Acknowledge one or more reports, marking them as reviewed without taking action on the files.

**Request body**

```json
{ "ids": [1, 2, 3] }
```

**Response**

```json
{ "status": "success" }
```

---

## Users

### `GET /admin/users`

List users with usage totals. Query: `sort` (`created` default, `size`, `uploads`, `egress`, `ratio` for egress over size, `last_upload`), `order` (`desc` default, `asc`), `banned=true` (banned only), `with_balance=true` (users with an active paid quota), `page`, `count` (max 500). Each row has `pubkey`, `created`, `is_admin`, `banned`, `paid_until`, `file_count`, `total_size`, `egress_bytes`, `traffic_ratio` (egress over size, null with no data), `last_upload`. The admin UI Users tab uses it and keeps sort, order, filters and page in the URL. Usage columns and sorts refresh every 5 minutes.

### `GET /admin/user/{pubkey}`

Return detailed info for a user identified by their hex-encoded pubkey.

**Query parameters**

| Parameter | Type | Default | Description                       |
| --------- | ---- | ------- | --------------------------------- |
| `page`    | int  | `0`     | Page of file results (zero-based) |
| `count`   | int  | `50`    | Files per page (max 100)          |

**Response**

```json
{
  "status": "success",
  "data": {
    "pubkey": "abc123...",
    "is_admin": false,
    "banned": false,
    "ban_reason": "spam",
    "file_count": 5,
    "total_size": 2097152,
    "created": "2025-06-01T12:00:00Z",
    "files": {
      "count": 5,
      "page": 0,
      "total": 5,
      "files": [
        /* same shape as GET /admin/files, including stats */
      ]
    }
  }
}
```

---

### `POST /admin/user/{pubkey}/ban`

Ban a pubkey. Banned pubkeys are rejected on every authenticated write path:
Blossom upload, media, mirror, delete and report, and NIP-96 upload and delete.
Existing files stay online; ban them separately if they must stop being served.

The pubkey does not have to be known to the server; the user row is created on
demand so a key can be banned before its first request. Admins cannot be banned
(demote first), and you cannot ban yourself.

**Request body** (optional)

```json
{ "reason": "spam" }
```

**Response**

```json
{ "status": "success", "message": "Banned abc123..." }
```

---

### `DELETE /admin/user/{pubkey}/ban`

Lift a ban and clear the stored reason.

**Response**

```json
{ "status": "success", "message": "Unbanned abc123..." }
```

---

### `DELETE /admin/user/{pubkey}/purge`

Delete all files belonging to a user. Each file's ownership records, database entry, and physical file are removed.

**Response**

```json
{ "status": "success" }
```

---

## Dynamic Config

These endpoints manage the database-backed configuration layer. Keys set here
override the same keys in `config.yaml`. Changes are picked up by the running
server within 30 seconds (DB poll interval) or immediately if the config file
also changes.

Keys use dot-notation for nested YAML paths (e.g. `max_upload_bytes`,
`payments.cost`).

Media sandbox keys (see `docs/media-sandbox.md`), also editable in the admin UI config editor:

| Key | Default | Meaning |
|---|---|---|
| `media_worker_timeout_secs` | `120` | Wall-clock limit for one sandboxed media job. On expiry the worker is killed and the upload is rejected. |
| `media_worker_memory_mb` | `2048` | Address space limit of the media worker process, in MiB. |

Payment keys, also editable in the admin UI config editor:

| Key | Default | Meaning |
|---|---|---|
| `payment_repair_days` | `7` | On start and after the LND invoice stream reconnects, unpaid invoices created within this many days are looked up in LND by payment hash. Those LND reports settled are credited once. `0` turns the lookup off. |

### `GET /admin/config`

List all database config overrides.

**Response**

```json
{
  "status": "success",
  "data": [
    { "key": "max_upload_bytes", "value": "209715200" },
    { "key": "webhook_url",      "value": "https://hooks.example.com/notify" }
  ]
}
```

---

### `PUT /admin/config/{key}`

Set (upsert) a config override. The value is always a string; the server
parses it as boolean / integer / float / string in that order.

**Request body**

```json
{ "value": "209715200" }
```

**Response**

```json
{ "status": "success" }
```

---

### `DELETE /admin/config/{key}`

Remove a config override, reverting to the static `config.yaml` value on the
next reload.

**Response**

```json
{ "status": "success" }
```

---

## Label auto-delete

### `GET|POST /admin/label-models`, `DELETE /admin/label-models/{name}`

List, add or remove label models. `POST` takes `name`, `model_type` (`vit`, `generic_llm` or `taxonomy`), the type's fields, and optional `label_exclude` (comma separated) and `min_confidence`.

- `vit`: `hf_repo`.
- `generic_llm`: `api_url`, `llm_model`, optional `api_key` and `prompt`.
- `taxonomy`: `head_path` (a `head.safetensors` with `weight`, `bias`, `thresholds` and the class names in its metadata, from `training/export_head.py`) or `hf_repo` (a repo holding `head.safetensors`), and optional `backbone` (a Hugging Face repo or a local folder with `config.json` and `model.safetensors`, default `google/siglip2-base-patch16-224`). Each class above its trained threshold (and above `min_confidence` when set) is stored with its probability as the confidence. There is no taxonomy model unless one is added, so it is off by default.

Taxonomy labels describe an image and are not a moderation signal: flag terms, delete terms and the purge below skip them. To act on one on purpose, prefix the term with the model name, for example `taxonomy-v1:nude`. A term with a `model:` prefix applies only to that model.

### `GET|PUT|DELETE /admin/label-delete-terms`

Read, replace (`{ "terms": ["gore"] }`) or clear the terms that delete a file when the labeler applies a matching label (case-insensitive substring, score at least `label_delete_min_confidence`, default 0.8). Join parts with `+` to require a combination (the order of the parts does not matter, `dog+beach` is the same term as `beach+dog`): `beach+dog` deletes only a file that has a label containing `beach` and a label containing `dog`, each scoring at least the minimum confidence (the audit confidence is the lowest of the parts). Reviewed files are deleted too and the hash is banned. `label_delete_dry_run` (default `true`) only records and flags matches.

The terms are checked after every label apply, against all labels stored for the file from every model, so a combination such as `child+nsfw` fires when its parts come from different models in different passes. A term prefixed with `model:` only counts labels of that model. Taxonomy labels are not counted unless named by a prefix. Stored labels with an unknown confidence (rows written before the `confidence` column existed) never trigger a live delete: they are recorded in `label_deletions` with `dry_run` set and reason `unknown confidence, dry run only`, and logged as dry run matches. No default confidence is assumed.

### `POST /admin/label-deletions/sweep`

Apply the delete terms to every existing file using all of its stored labels. Query `dry_run` (default `true`). The response has `dry_run`, `count` and `files` (hash, term, label, `unknown_confidence`). With `dry_run=true` nothing is written. With `dry_run=false` each match is audited and deleted, except files whose match relies on an unknown confidence, which are only recorded as dry run rows.

### `GET /admin/label-deletions`

Audit rows (file hash, uploader pubkeys, term, label, model, confidence, reason). Query: `dry_run=true` lists files that would be deleted, `dry_run=false` the real deletions, `offset`, `limit` (max 500).

### `GET|POST /admin/label-deletions/purge`

Delete every existing file whose label contains a term, without waiting for the labeler. `GET ?term=gore` returns how many files would be deleted; `POST {"term": "gore"}` deletes them in the background (hashes banned, reviewed files included, audit rows reason `label:<term> (admin purge)`). Ignores dry run: it is an explicit admin action. The admin UI shows a "Delete existing files" button on each delete term.

## Error responses

All endpoints return a consistent error envelope on failure:

```json
{
  "status": "error",
  "message": "User is not an admin"
}
```

HTTP status `500` is used for server-side errors; auth failures return the error envelope with status `200` (check the `status` field).
