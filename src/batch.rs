// SPDX-License-Identifier: AGPL-3.0-only
// SPDX-FileCopyrightText: 2026 KATO Hayate <dev@hayatek.jp>

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::{Chars, SplitWhitespace};

use anyhow::{Result, anyhow};
use axum::Json;
use axum::extract::{Path as AxPath, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as base64;
use futures::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use tokio::fs::try_exists;
use tracing::{info, trace, warn};
use url::Url;

use crate::AppState;
use crate::hash::verify_password;
use crate::jwt;
use crate::jwt::{Claims, LfsClaims, UserClaims};
use crate::users::{User, UserDB};

/// The content type for LFS.
const CONTENT_TYPE: &str = "application/vnd.git-lfs+json";

/// Batch API Operation.
#[derive(Debug, Deserialize)]
pub(crate) enum Operation {
    #[serde(rename = "upload")]
    Upload,
    #[serde(rename = "download")]
    Download,
}

/// Batch API Transfer Method.
///
/// The default is [`Self::Basic`].
#[derive(Debug, Deserialize, Serialize, PartialEq)]
pub(crate) enum Transfer {
    #[serde(rename = "basic")]
    Basic,
    #[serde(other)]
    Unknown,
}

impl Default for Transfer {
    fn default() -> Self {
        Self::Basic
    }
}

/// Batch API Hash Algorithm.
///
/// The default is [`Self::Sha256`]
#[derive(Debug, Deserialize, Serialize)]
pub(crate) enum HashAlgo {
    #[serde(rename = "sha256")]
    Sha256,
}

impl Default for HashAlgo {
    fn default() -> Self {
        Self::Sha256
    }
}

/// Git Reference.
#[derive(Debug, Deserialize)]
pub(crate) struct BatchRequestRef {
    pub(crate) name: String,
}

/// Git LFS Object.
#[derive(Debug, Deserialize)]
pub(crate) struct BatchRequestObject {
    pub(crate) oid: String,
    pub(crate) size: u64,
}

/// Git LFS Batch API request.
///
/// ## See also
/// * https://github.com/git-lfs/git-lfs/blob/main/docs/api/batch.md
#[derive(Debug, Deserialize)]
pub(crate) struct BatchRequest {
    /// Operation
    pub(crate) operation: Operation,
    /// Transfer methods, default is [`Transfer::Basic`]
    pub(crate) transfers: Option<Vec<Transfer>>,
    /// Git reference
    pub(crate) r#ref: Option<BatchRequestRef>,
    /// LFS objects
    pub(crate) objects: Vec<BatchRequestObject>,
    /// Hash algorithm, default is [`HashAlgo::Sha256`]
    pub(crate) hash_algo: Option<HashAlgo>,
}

/// Batch API action types.
#[derive(Debug, Serialize, Eq, Hash, PartialEq, Deserialize)]
pub(crate) enum BatchResponseObjectActionType {
    #[serde(rename = "download")]
    Download,
    #[serde(rename = "upload")]
    Upload,
    #[serde(rename = "verify")]
    Verify,
}

/// Batch API action.
#[derive(Debug, Serialize)]
pub(crate) struct BatchResponseObjectAction {
    pub(crate) href: Url,
    pub(crate) header: HashMap<String, String>,
    #[serde(with = "time::serde::rfc3339")]
    pub(crate) expires_at: OffsetDateTime,
}

/// Batch API error.
#[derive(Debug, Serialize)]
pub(crate) struct BatchResponseObjectError {
    pub(crate) code: u16, // StatusCode::VARIANT.as_u16()
    pub(crate) message: String,
}

/// Batch API object response.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum BatchResponseObject {
    Ok {
        oid: String,
        size: u64,
        authenticated: Option<bool>,
        actions: HashMap<BatchResponseObjectActionType, BatchResponseObjectAction>,
    },
    Err {
        oid: String,
        size: u64,
        error: BatchResponseObjectError,
    },
}

/// Git LFS Batch API response.
///
/// ## See also
/// * https://github.com/git-lfs/git-lfs/blob/main/docs/api/batch.md
#[derive(Debug, Serialize)]
pub(crate) struct BatchResponse {
    /// Transfer adapter
    pub(crate) transfer: Transfer,
    /// LFS Objects
    pub(crate) objects: Vec<BatchResponseObject>,
    /// LFS object hash algorithm
    pub(crate) hash_algo: HashAlgo,
}

/// Checks if the `content-type` header in the provided `HeaderMap` matches the
/// expected value of `application/vnd.git-lfs+json`.
///
/// ## Parameters
/// - `headers`: A reference to a [`HeaderMap`] containing the HTTP headers to validate.
///
/// ## Returns
/// - `true` if the `content-type` header exists and matches `application/vnd.git-lfs+json`.
/// - `false` if the `content-type` header is missing, cannot be converted to a valid string,
///   or does not match the expected value.
fn validate_content_type(headers: &HeaderMap) -> bool {
    headers
        .get("content-type")
        .and_then(|ct| ct.to_str().ok())
        .map_or(false, |ct| ct.starts_with(CONTENT_TYPE))
}

/// Checks if the `accept` header in the provided `HeaderMap` matches the
/// expected value of `application/vnd.git-lfs+json` or `*/*.
///
/// ## Parameters
/// - `headers`: A reference to a [`HeaderMap`] containing the HTTP headers to validate.
///
/// ## Returns
/// - `true` if the `accept` header exists and matches `application/vnd.git-lfs+json` or `*/*`.
/// - `false` if the `accept` header is missing, cannot be converted to a valid string,
///   or does not match the expected value.
fn validate_accept(headers: &HeaderMap) -> bool {
    headers
        .get("accept")
        .and_then(|ct| ct.to_str().ok())
        .map_or(false, |ct| {
            ct.starts_with(CONTENT_TYPE) || ct.starts_with("*/*")
        })
}

/// Determines the authority (`host[:port]`) the client used to reach the server.
///
/// HTTP/2 (and HTTP/1.1 requests in absolute-form) carry the authority in the
/// request URI (the `:authority` pseudo-header for HTTP/2), while ordinary
/// HTTP/1.1 requests carry it in the `Host` header. The URI authority takes
/// precedence, as required by RFC 9110 §7.2; the `Host` header is used as a
/// fallback. Any userinfo in the URI authority is discarded.
///
/// ## Parameters
/// - `uri`: The request URI.
/// - `headers`: The request headers.
///
/// ## Returns
/// - `Some(authority)` if the authority could be determined.
/// - `None` if neither the URI nor a valid `Host` header provides it.
fn request_authority(uri: &Uri, headers: &HeaderMap) -> Option<String> {
    if let Some(authority) = uri.authority() {
        return Some(match authority.port() {
            Some(port) => format!("{}:{}", authority.host(), port),
            None => authority.host().to_string(),
        });
    }
    headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .filter(|host| !host.is_empty())
        .map(str::to_string)
}

fn content_type_headers() -> HeaderMap {
    HeaderMap::from_iter([(header::CONTENT_TYPE, HeaderValue::from_static(CONTENT_TYPE))])
}

fn basic_auth_header() -> HeaderValue {
    HeaderValue::from_static("Basic realm=\"Git LFS\"")
}

/// Constructs a full file system path to a specific object within a base directory
/// using an object ID (OID). The OID is used to create a directory structure and
/// filename.
///
/// The function processes the provided OID in pairs of characters to determine
/// subdirectory names. These subdirectories are appended to the base path until
/// the first pair is resolved. The rest of the OID determines the file name.
///
/// ## Parameters
///
/// - `base`: A reference to the base directory [`Path`] where the object resides.
/// - `oid`: A string slice representing the object identifier (OID).
///
/// # Returns
///
/// Returns the constructed [`PathBuf`] representing the file path of the object.
fn get_object_path(base: &Path, oid: &str) -> PathBuf {
    let mut path: PathBuf = base.to_path_buf();
    let mut filename: String = String::new();
    let mut chars: Chars = oid.chars();
    while let Some(c1) = chars.next() {
        if let Some(c2) = chars.next() {
            path.push(format!("{}{}", c1, c2));
            // TODO: Recursively search for the appropriate directory
            break;
        } else {
            filename.push(c1);
        }
    }
    filename += &chars.collect::<String>();
    path.join(filename)
}

/// Checks whether an object with the specified object ID (OID) exists in the file structure.
///
/// This function searches for a file based on the given base directory and the object ID.
/// The OID is expected to be a string where the file structure is organized such that the
/// first two characters form a subdirectory name, and the remaining portion of the OID
/// determines the file name within that subdirectory.
///
/// ## Parameters
///
/// - `base`: A reference to the base directory path where the search begins.
/// - `oid`: A string containing the object ID used to locate the file.
///
/// ## Returns
///
/// - `Ok(true)` if the file corresponding to the OID exists in the expected
///   directory structure under the given base directory.
/// - `Ok(false)` if the file does not exist.
/// - `Err` if checking the file system fails.
async fn is_object_exists(base: &Path, oid: &str) -> std::io::Result<bool> {
    try_exists(&get_object_path(base, oid)).await
}

/// Validates if a given string is a valid SHA-256 hash.
///
/// A valid SHA-256 hash must meet the following criteria:
/// 1. It must be exactly 64 characters long.
/// 2. It must consist only of valid hexadecimal digits (0-9, a-f, A-F).
///
/// ## Parameters
///
/// - `sha256`: A string slice representing the potential SHA-256 hash to validate.
///
/// ## Returns
///
/// - `true` if the input string is a valid SHA-256 hash.
/// - `false` otherwise.
///
/// ## Examples
///
/// ```
/// let valid_hash = "9c1185a5c5e9fc54612808977ee8f548b2258d31aaa24972e4ff50c5bfb8a7b8";
/// let invalid_hash = "invalid_hash_string";
///
/// assert!(validate_sha256(valid_hash));
/// assert!(!validate_sha256(invalid_hash));
/// ```
fn validate_sha256(sha256: &str) -> bool {
    sha256.len() == 64 && sha256.chars().all(|c| c.is_ascii_hexdigit())
}

/// Authenticates a user based on the `Authorization` header present in the incoming request.
///
/// ## Parameters
///
/// - `user_db`: A reference to the [`UserDB`], which contains user details and credentials.
/// - `headers`: A reference to the [`HeaderMap`] containing the HTTP request headers.
///
/// ## Returns
///
/// Returns a `Result` that:
/// - On success, contains an immutable reference to an authenticated user (`&User`).
/// - On failure, returns an error describing why the authentication failed.
///
/// ## Behavior
///
/// 1. Extracts the `Authorization` header from the provided `headers`.
/// 2. Validates the authentication scheme, which must be `Basic` (case insensitive).
/// 3. Decodes the Base64-encoded credentials.
/// 4. Splits the decoded credentials into a `username` and `password`.
/// 5. Verifies the provided password against the stored hash for the user from the `user_db`.
/// 6. Returns the user associated with the credentials if authentication is successful.
/// 7. If no `Authorization` header is provided, or if authentication fails, it defaults to returning
///    a reference to the "anonymous" user (if present in the `user_db`).
///
/// ## Errors
///
/// This function will return an error if:
/// - The `Authorization` header is missing or malformed.
/// - The authentication scheme is unsupported (not `Basic`).
/// - The Base64 decoding of the credentials fails.
/// - The credentials are missing a username or password.
/// - The username is not found in the `user_db`.
/// - The password verification fails.
async fn authenticate<'a>(user_db: &'a UserDB, headers: &HeaderMap) -> Result<&'a User> {
    if let Some(authorization) = headers.get(header::AUTHORIZATION) {
        let mut iter: SplitWhitespace = authorization.to_str()?.split_whitespace();
        let method: &str = &iter.next().unwrap_or("").to_lowercase();
        if method != "basic" {
            return Err(anyhow!("Unsupported authentication method: {}", method));
        }
        let credential: &str = iter.next().unwrap_or("");
        if credential.is_empty() {
            return Err(anyhow!("Empty authorization credential"));
        }
        let decoded: String = String::from_utf8(base64.decode(credential)?)?;
        if let Some((username, password)) = decoded.split_once(':') {
            if let Some(user) = user_db.users.get(username) {
                if verify_password(password, &user.password_hash).await? {
                    return Ok(&user);
                }
            } else {
                return Err(anyhow!("User not found: {}", username));
            }
        } else {
            return Err(anyhow!("Invalid authorization credential"));
        }
    }
    user_db
        .users
        .get("anonymous")
        .ok_or_else(|| anyhow!("Anonymous user is not configured"))
}

/// Handles LFS batch API requests.
pub(crate) async fn handle(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
    AxPath((user, repo)): AxPath<(String, String)>,
    Json(payload): Json<BatchRequest>,
) -> (StatusCode, HeaderMap, Json<Value>) {
    trace!("headers: {:#?}", headers);
    if !validate_content_type(&headers) {
        warn!("Invalid content-type: {:?}", headers.get("content-type"));
        return (
            StatusCode::BAD_REQUEST,
            content_type_headers(),
            Json(json!({
                "message": "Invalid Content-Type",
                // TODO: Add `documentation_url` and `request_id`
            })),
        );
    }
    if !validate_accept(&headers) {
        warn!("Invalid accept: {:?}", headers.get("accept"));
        return (
            StatusCode::NOT_ACCEPTABLE,
            content_type_headers(),
            Json(json!({
                "message": format!("Accept header should be {}", CONTENT_TYPE),
                // TODO: Add `documentation_url` and `request_id`
            })),
        );
    }
    trace!("user: {}, repo: {}, payload: {:#?}", user, repo, payload);
    let mut base_path: PathBuf = PathBuf::new();
    base_path.push(&state.config.storage_dir);
    base_path.push(format!("{}/{}/objects", user, repo));
    let host = match request_authority(&uri, &headers) {
        Some(host) => host,
        None => {
            warn!("Missing or invalid Host header");
            return (
                StatusCode::BAD_REQUEST,
                content_type_headers(),
                Json(json!({"message": "Missing or invalid Host header"})),
            );
        }
    };
    let host = host.as_str();
    let auth_user: &User;
    match authenticate(&state.user_db, &headers).await {
        Ok(user) => auth_user = user,
        Err(e) => {
            warn!("Authentication error: {}", e);
            return (
                StatusCode::UNAUTHORIZED,
                content_type_headers(),
                Json(json!({
                    "message": "Authentication error",
                    // TODO: Add `documentation_url` and `request_id`
                })),
            );
        }
    }
    match payload.operation {
        Operation::Upload => {
            info!(
                "Batch upload request to {}/{} by user {}",
                user, repo, auth_user.name
            );
            if auth_user.name == "anonymous" {
                warn!(
                    "Write access to {}/{} by user anonymous was denied",
                    user, repo
                );
                return (
                    StatusCode::UNAUTHORIZED,
                    HeaderMap::from_iter([
                        (header::CONTENT_TYPE, HeaderValue::from_static(CONTENT_TYPE)),
                        (header::WWW_AUTHENTICATE, basic_auth_header()),
                    ]),
                    Json(json!({
                        "message": "Authentication error",
                        // TODO: Add `documentation_url` and `request_id`
                    })),
                );
            }
            if let Some(permission) = auth_user.permissions.get(&format!(
                "{}/{}",
                user,
                repo.strip_suffix(".git").unwrap_or(&repo)
            )) {
                if !permission.write {
                    warn!(
                        "Write access to {} by user {} was denied",
                        permission.repo, auth_user.name
                    );
                    return (
                        StatusCode::FORBIDDEN,
                        HeaderMap::from_iter([(
                            header::CONTENT_TYPE,
                            HeaderValue::from_static(CONTENT_TYPE),
                        )]),
                        Json(json!({
                            "message": format!("You do not have a write permission to {}", permission.repo),
                            // TODO: Add `documentation_url` and `request_id`
                        })),
                    );
                }
                info!(
                    "Write access to {} by user {} has been authenticated",
                    permission.repo, auth_user.name
                );
            } else if let Some(permission) = auth_user.permissions.get(&format!("{user}/*")) {
                if !permission.write {
                    warn!(
                        "Write access to {} by user {} was denied",
                        permission.repo, auth_user.name
                    );
                    return (
                        StatusCode::FORBIDDEN,
                        HeaderMap::from_iter([(
                            header::CONTENT_TYPE,
                            HeaderValue::from_static(CONTENT_TYPE),
                        )]),
                        Json(json!({
                            "message": format!("You do not have a write permission to {}", permission.repo),
                            // TODO: Add `documentation_url` and `request_id`
                        })),
                    );
                }
                info!(
                    "Write access to {} by user {} has been authenticated",
                    permission.repo, auth_user.name
                );
            } else {
                warn!(
                    "Write access to {}/{} by user {} was denied",
                    user, repo, auth_user.name
                );
                return (
                    StatusCode::NOT_FOUND,
                    content_type_headers(),
                    Json(json!({
                        "message": "Repository not found",
                        // TODO: Add `documentation_url` and `request_id`
                    })),
                );
            }
            if let Some(transfers) = payload.transfers
                && !transfers.contains(&Transfer::Basic)
            {
                warn!("Client does not support basic transfer adapter");
                return (
                    StatusCode::NOT_ACCEPTABLE,
                    content_type_headers(),
                    Json(json!({
                        "message": "Unacceptable transfer adapters"
                    })),
                );
            }
            let now: OffsetDateTime = OffsetDateTime::now_utc().truncate_to_second();
            let expires_at: OffsetDateTime = now + Duration::hours(1); // TODO: Use config
            // TODO: fallocate
            // NOTE: If `fallocate` fails for even a single object, return an error for all objects not present on the server.
            let response = BatchResponse {
                transfer: Transfer::Basic,
                objects: join_all(payload.objects.iter().map(|o| async {
                    if !validate_sha256(&o.oid) {
                        warn!("Invalid SHA-256 hash detected: {}", o.oid);
                        return BatchResponseObject::Err {
                            oid: o.oid.clone(),
                            size: o.size,
                            error: BatchResponseObjectError {
                                code: StatusCode::NOT_ACCEPTABLE.as_u16(),
                                message: "Invalid SHA-256 hash".to_string(),
                            },
                        };
                    }
                    let mut actions: HashMap<
                        BatchResponseObjectActionType,
                        BatchResponseObjectAction,
                    > = HashMap::new();
                    let object_exists = match is_object_exists(&base_path, &o.oid).await {
                        Ok(exists) => exists,
                        Err(error) => {
                            warn!("Failed to check object existence: {error}");
                            return BatchResponseObject::Err {
                                oid: o.oid.clone(),
                                size: o.size,
                                error: BatchResponseObjectError {
                                    code: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                                    message: "Failed to check object existence".to_string(),
                                },
                            };
                        }
                    };
                    if !object_exists {
                        let claims = Claims {
                            exp: expires_at,
                            iat: now,
                            iss: "OxLFS".to_string(),
                            user: UserClaims {
                                name: auth_user.name.clone(),
                            },
                            lfs: LfsClaims {
                                user: user.clone(),
                                repo: repo.clone(),
                                oid: o.oid.clone(),
                                action: BatchResponseObjectActionType::Upload,
                            },
                        };
                        let jwt: String = match jwt::encode(claims, &state.config.jwt_secret) {
                            Ok(jwt) => jwt,
                            Err(error) => {
                                warn!("Failed to create upload token: {error}");
                                return BatchResponseObject::Err {
                                    oid: o.oid.clone(),
                                    size: o.size,
                                    error: BatchResponseObjectError {
                                        code: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                                        message: "Failed to create upload action".to_string(),
                                    },
                                };
                            }
                        };
                        let header: HashMap<String, String> = HashMap::from_iter([(
                            header::AUTHORIZATION.to_string(),
                            format!("Bearer {}", jwt),
                        )]);
                        let href: Url = match format!(
                            "http{}://{}{}/upload",
                            if state.config.tls { "s" } else { "" },
                            host,
                            state.lfs_endpoint,
                        )
                        .replacen("{user}", &user, 1)
                        .replacen("{repo}", &repo, 1)
                        .parse()
                        {
                            Ok(href) => href,
                            Err(error) => {
                                warn!("Failed to build upload URL: {error}");
                                return BatchResponseObject::Err {
                                    oid: o.oid.clone(),
                                    size: o.size,
                                    error: BatchResponseObjectError {
                                        code: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                                        message: "Failed to create upload action".to_string(),
                                    },
                                };
                            }
                        };
                        // TODO: Support verify action
                        actions.insert(
                            BatchResponseObjectActionType::Upload,
                            BatchResponseObjectAction {
                                href,
                                header,
                                expires_at,
                            },
                        );
                    }
                    BatchResponseObject::Ok {
                        oid: o.oid.clone(),
                        size: o.size,
                        authenticated: Some(true),
                        actions,
                    }
                }))
                .await,
                hash_algo: HashAlgo::Sha256,
            };
            info!("Successfully generated response for batch upload request");
            (
                StatusCode::OK,
                content_type_headers(),
                Json(match serde_json::to_value(response) {
                    Ok(value) => value,
                    Err(error) => {
                        warn!("Failed to serialize batch upload response: {error}");
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            content_type_headers(),
                            Json(json!({"message": "Internal server error"})),
                        );
                    }
                }),
            )
        }
        Operation::Download => {
            info!(
                "Batch download request to {}/{} by user {}",
                user, repo, auth_user.name
            );
            if let Some(permission) = auth_user.permissions.get(&format!(
                "{}/{}",
                user,
                repo.strip_suffix(".git").unwrap_or(&repo)
            )) {
                if !permission.read {
                    warn!(
                        "Read access to {} by user {} was denied",
                        permission.repo, auth_user.name
                    );
                    if auth_user.name == "anonymous" {
                        return (
                            StatusCode::UNAUTHORIZED,
                            HeaderMap::from_iter([
                                (header::CONTENT_TYPE, HeaderValue::from_static(CONTENT_TYPE)),
                                (header::WWW_AUTHENTICATE, basic_auth_header()),
                            ]),
                            Json(json!({
                                "message": "Authentication error",
                                // TODO: Add `documentation_url` and `request_id`
                            })),
                        );
                    }
                    return (
                        StatusCode::NOT_FOUND,
                        HeaderMap::from_iter([(
                            header::CONTENT_TYPE,
                            HeaderValue::from_static(CONTENT_TYPE),
                        )]),
                        Json(json!({
                            "message": "Repository not found",
                            // TODO: Add `documentation_url` and `request_id`
                        })),
                    );
                }
                info!(
                    "Read access to {} by user {} has been authenticated",
                    permission.repo, auth_user.name
                );
            } else if let Some(permission) = auth_user.permissions.get(&format!("{user}/*")) {
                if !permission.read {
                    warn!(
                        "Read access to {} by user {} was denied",
                        permission.repo, auth_user.name
                    );
                    if auth_user.name == "anonymous" {
                        return (
                            StatusCode::UNAUTHORIZED,
                            HeaderMap::from_iter([
                                (header::CONTENT_TYPE, HeaderValue::from_static(CONTENT_TYPE)),
                                (header::WWW_AUTHENTICATE, basic_auth_header()),
                            ]),
                            Json(json!({
                                "message": "Authentication error",
                                // TODO: Add `documentation_url` and `request_id`
                            })),
                        );
                    }
                    return (
                        StatusCode::NOT_FOUND,
                        HeaderMap::from_iter([(
                            header::CONTENT_TYPE,
                            HeaderValue::from_static(CONTENT_TYPE),
                        )]),
                        Json(json!({
                            "message": "Repository not found",
                            // TODO: Add `documentation_url` and `request_id`
                        })),
                    );
                }
                info!(
                    "Read access to {} by user {} has been authenticated",
                    permission.repo, auth_user.name
                );
            } else {
                warn!(
                    "Read access to {}/{} by user {} was denied",
                    user, repo, auth_user.name
                );
                if auth_user.name == "anonymous" {
                    return (
                        StatusCode::UNAUTHORIZED,
                        HeaderMap::from_iter([
                            (header::CONTENT_TYPE, HeaderValue::from_static(CONTENT_TYPE)),
                            (header::WWW_AUTHENTICATE, basic_auth_header()),
                        ]),
                        Json(json!({
                            "message": "Authentication error",
                            // TODO: Add `documentation_url` and `request_id`
                        })),
                    );
                }
                return (
                    StatusCode::NOT_FOUND,
                    content_type_headers(),
                    Json(json!({
                        "message": "Repository not found",
                        // TODO: Add `documentation_url` and `request_id`
                    })),
                );
            }
            if let Some(transfers) = payload.transfers
                && !transfers.contains(&Transfer::Basic)
            {
                warn!("Client does not support basic transfer adapter");
                return (
                    StatusCode::NOT_ACCEPTABLE,
                    content_type_headers(),
                    Json(json!({
                        "message": "Unacceptable transfer adapters"
                    })),
                );
            }
            let now: OffsetDateTime = OffsetDateTime::now_utc().truncate_to_second();
            let expires_at: OffsetDateTime = now + Duration::hours(1); // TODO: Use config
            let response = BatchResponse {
                transfer: Transfer::Basic,
                objects: join_all(payload.objects.iter().map(|o| async {
                    if !validate_sha256(&o.oid) {
                        warn!("Invalid SHA-256 hash detected: {}", o.oid);
                        return BatchResponseObject::Err {
                            oid: o.oid.clone(),
                            size: o.size,
                            error: BatchResponseObjectError {
                                code: StatusCode::NOT_ACCEPTABLE.as_u16(),
                                message: "Invalid SHA-256 hash".to_string(),
                            },
                        };
                    }
                    let mut actions: HashMap<
                        BatchResponseObjectActionType,
                        BatchResponseObjectAction,
                    > = HashMap::new();
                    // TODO: Authentication
                    let object_path: PathBuf = get_object_path(&base_path, &o.oid);
                    // TODO: Check object size
                    let object_exists = match try_exists(&object_path).await {
                        Ok(exists) => exists,
                        Err(error) => {
                            warn!("Failed to check object existence: {error}");
                            return BatchResponseObject::Err {
                                oid: o.oid.clone(),
                                size: o.size,
                                error: BatchResponseObjectError {
                                    code: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                                    message: "Failed to check object existence".to_string(),
                                },
                            };
                        }
                    };
                    if object_exists {
                        let claims = Claims {
                            exp: expires_at,
                            iat: now,
                            iss: "OxLFS".to_string(),
                            user: UserClaims {
                                name: auth_user.name.clone(),
                            },
                            lfs: LfsClaims {
                                user: user.clone(),
                                repo: repo.clone(),
                                oid: o.oid.clone(),
                                action: BatchResponseObjectActionType::Download,
                            },
                        };
                        let jwt: String = match jwt::encode(claims, &state.config.jwt_secret) {
                            Ok(jwt) => jwt,
                            Err(error) => {
                                warn!("Failed to create download token: {error}");
                                return BatchResponseObject::Err {
                                    oid: o.oid.clone(),
                                    size: o.size,
                                    error: BatchResponseObjectError {
                                        code: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                                        message: "Failed to create download action".to_string(),
                                    },
                                };
                            }
                        };
                        let header: HashMap<String, String> = HashMap::from_iter([(
                            header::AUTHORIZATION.to_string(),
                            format!("Bearer {}", jwt),
                        )]);
                        let href: Url = match format!(
                            "http{}://{}{}/download",
                            if state.config.tls { "s" } else { "" },
                            host,
                            state.lfs_endpoint,
                        )
                        .replacen("{user}", &user, 1)
                        .replacen("{repo}", &repo, 1)
                        .parse()
                        {
                            Ok(href) => href,
                            Err(error) => {
                                warn!("Failed to build download URL: {error}");
                                return BatchResponseObject::Err {
                                    oid: o.oid.clone(),
                                    size: o.size,
                                    error: BatchResponseObjectError {
                                        code: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                                        message: "Failed to create download action".to_string(),
                                    },
                                };
                            }
                        };
                        actions.insert(
                            BatchResponseObjectActionType::Download,
                            BatchResponseObjectAction {
                                href,
                                header,
                                expires_at,
                            },
                        );
                        BatchResponseObject::Ok {
                            oid: o.oid.clone(),
                            size: o.size,
                            authenticated: Some(true),
                            actions,
                        }
                    } else {
                        warn!("Requested object not found, oid {}", o.oid);
                        BatchResponseObject::Err {
                            oid: o.oid.clone(),
                            size: o.size,
                            error: BatchResponseObjectError {
                                code: 404,
                                message: "Object not found".to_string(),
                            },
                        }
                    }
                }))
                .await,
                hash_algo: HashAlgo::Sha256,
            };
            info!("Successfully generated response for batch download request");
            (
                StatusCode::OK,
                content_type_headers(),
                Json(match serde_json::to_value(response) {
                    Ok(value) => value,
                    Err(error) => {
                        warn!("Failed to serialize batch download response: {error}");
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            content_type_headers(),
                            Json(json!({"message": "Internal server error"})),
                        );
                    }
                }),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers_with_host(host: &str) -> HeaderMap {
        HeaderMap::from_iter([(header::HOST, HeaderValue::from_str(host).unwrap())])
    }

    #[test]
    fn authority_from_host_header() {
        let uri: Uri = "/bob/secret/info/lfs/objects/batch".parse().unwrap();
        assert_eq!(
            request_authority(&uri, &headers_with_host("localhost:18443")).as_deref(),
            Some("localhost:18443")
        );
    }

    #[test]
    fn authority_from_uri_without_host_header() {
        // HTTP/2 requests carry the authority in the `:authority` pseudo-header.
        let uri: Uri = "https://localhost:18443/bob/secret/info/lfs/objects/batch"
            .parse()
            .unwrap();
        assert_eq!(
            request_authority(&uri, &HeaderMap::new()).as_deref(),
            Some("localhost:18443")
        );
    }

    #[test]
    fn authority_from_uri_takes_precedence() {
        let uri: Uri = "https://example.com/bob/secret/info/lfs/objects/batch"
            .parse()
            .unwrap();
        assert_eq!(
            request_authority(&uri, &headers_with_host("other.example")).as_deref(),
            Some("example.com")
        );
    }

    #[test]
    fn authority_strips_userinfo() {
        let uri: Uri = "https://bob:password@[::1]:8443/info/lfs".parse().unwrap();
        assert_eq!(
            request_authority(&uri, &HeaderMap::new()).as_deref(),
            Some("[::1]:8443")
        );
    }

    #[test]
    fn authority_missing() {
        let uri: Uri = "/info/lfs".parse().unwrap();
        assert_eq!(request_authority(&uri, &HeaderMap::new()), None);
        assert_eq!(request_authority(&uri, &headers_with_host("")), None);
    }
}
