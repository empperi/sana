use axum::{
    extract::{State, FromRef},
    http::{StatusCode, request::Parts},
    routing::{get, post},
    Json, Router,
    async_trait,
    extract::FromRequestParts,
};
use axum_extra::extract::{cookie::{Cookie, Key, SameSite}, SignedCookieJar};
use serde::{Deserialize, Serialize};
use crate::state::{AppState, CombinedState};
use crate::db::users;
use crate::db::sessions as db_sessions;
use chrono::Utc;
use crate::logic::sessions;
use bcrypt::{hash, verify, DEFAULT_COST};
use uuid::Uuid;

pub struct UserSession {
    pub user_id: Uuid,
}

#[async_trait]
impl<S> FromRequestParts<S> for UserSession
where
    S: Send + Sync,
    AppState: FromRef<S>,
    Key: FromRef<S>,
{
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let jar: SignedCookieJar<Key> = SignedCookieJar::from_request_parts(parts, state).await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

        if let Some(cookie) = jar.get("session_id") {
            if let Ok(session_id) = Uuid::parse_str(cookie.value()) {
                let app_state = AppState::from_ref(state);
                match sessions::validate(&app_state, session_id).await {
                    Ok(Some(user_id)) => return Ok(UserSession { user_id }),
                    Ok(None) => {}
                    Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
                }
            }
        }

        Err(StatusCode::UNAUTHORIZED)
    }
}

pub fn router() -> Router<CombinedState> {
    Router::new()
        .route("/register", post(register))
        .route("/login", post(login))
        .route("/me", get(me))
        .route("/logout", post(logout))
}

#[derive(Deserialize)]
struct AuthPayload {
    username: String,
    password: String,
}

#[derive(Serialize)]
struct AuthResponse {
    user_id: Uuid,
    username: String,
}

#[derive(Serialize)]
struct ErrorResponse {
    error: String,
}

fn internal_error<E>(err: E) -> (StatusCode, Json<ErrorResponse>)
where
    E: std::error::Error,
{
    tracing::error!("Internal error: {}", err);
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ErrorResponse {
            error: "Internal server error".to_string(),
        }),
    )
}

fn set_session_cookie(jar: SignedCookieJar, session_id: Uuid, cookie_secure: bool) -> SignedCookieJar {
    let mut cookie = Cookie::new("session_id", session_id.to_string());
    cookie.set_path("/");
    cookie.set_http_only(true);
    cookie.set_same_site(SameSite::Lax);
    cookie.set_secure(cookie_secure);
    jar.add(cookie)
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|database_error| database_error.code())
        .map(|code| code.to_string())
        .is_some_and(|code| code == "23505")
}

async fn register(
    State(state): State<CombinedState>,
    jar: SignedCookieJar,
    Json(payload): Json<AuthPayload>,
) -> Result<(SignedCookieJar, Json<AuthResponse>), (StatusCode, Json<ErrorResponse>)> {
    if payload.username.is_empty() || payload.password.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse { error: "Username and password are required".to_string() }),
        ));
    }

    let hashed_password = hash(&payload.password, DEFAULT_COST).map_err(internal_error)?;

    let mut tx = state.app.db_pool.begin().await.map_err(internal_error)?;

    if users::get_user_by_username(&mut tx, &payload.username)
        .await
        .map_err(internal_error)?
        .is_some()
    {
        return Err((
            StatusCode::CONFLICT,
            Json(ErrorResponse { error: "Username already exists".to_string() }),
        ));
    }

    let user = match users::create_user(&mut tx, &payload.username, &hashed_password).await {
        Ok(user) => user,
        Err(error) if is_unique_violation(&error) => {
            return Err((
                StatusCode::CONFLICT,
                Json(ErrorResponse { error: "Username already exists".to_string() }),
            ));
        }
        Err(error) => return Err(internal_error(error)),
    };
    
    let general_id = Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
    crate::db::channels::join_channel(&mut tx, user.id, general_id).await.map_err(internal_error)?;

    let session = db_sessions::create_session(
        &mut tx,
        user.id,
        Utc::now() + sessions::SESSION_LIFETIME,
    )
    .await
    .map_err(internal_error)?;
    tx.commit().await.map_err(internal_error)?;

    let updated_jar = set_session_cookie(jar, session.id, state.config.cookie_secure);

    Ok((
        updated_jar,
        Json(AuthResponse {
            user_id: user.id,
            username: user.username,
        }),
    ))
}

async fn login(
    State(state): State<CombinedState>,
    jar: SignedCookieJar,
    Json(payload): Json<AuthPayload>,
) -> Result<(SignedCookieJar, Json<AuthResponse>), (StatusCode, Json<ErrorResponse>)> {
    let mut tx = state.app.db_pool.begin().await.map_err(internal_error)?;

    let user = match users::get_user_by_username(&mut tx, &payload.username).await.map_err(internal_error)? {
        Some(u) => u,
        None => {
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(ErrorResponse { error: "Invalid username or password".to_string() }),
            ));
        }
    };

    let valid = verify(&payload.password, &user.password).unwrap_or(false);
    if !valid {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(ErrorResponse { error: "Invalid username or password".to_string() }),
        ));
    }

    users::update_last_login(&mut tx, user.id).await.map_err(internal_error)?;
    tx.commit().await.map_err(internal_error)?;

    let session_id = sessions::start_session(&state.app.db_pool, user.id).await.map_err(internal_error)?;
    let updated_jar = set_session_cookie(jar, session_id, state.config.cookie_secure);

    Ok((
        updated_jar,
        Json(AuthResponse {
            user_id: user.id,
            username: user.username,
        }),
    ))
}

async fn me(
    State(state): State<AppState>,
    jar: SignedCookieJar,
) -> Result<Json<AuthResponse>, (StatusCode, Json<ErrorResponse>)> {
    if let Some(cookie) = jar.get("session_id") {
        if let Ok(session_id) = Uuid::parse_str(cookie.value()) {
            match sessions::validate(&state, session_id).await {
                Ok(Some(user_id)) => {
                    let mut tx = state.db_pool.begin().await.map_err(internal_error)?;
                    if let Some(user) = users::get_user_by_id(&mut tx, user_id)
                        .await
                        .map_err(internal_error)?
                    {
                        return Ok(Json(AuthResponse {
                            user_id: user.id,
                            username: user.username,
                        }));
                    }
                }
                Ok(None) => {}
                Err(error) => return Err(internal_error(error)),
            }
        }
    }

    Err((
        StatusCode::UNAUTHORIZED,
        Json(ErrorResponse { error: "Not logged in".to_string() }),
    ))
}

async fn logout(
    State(state): State<AppState>,
    jar: SignedCookieJar,
) -> Result<(SignedCookieJar, StatusCode), (StatusCode, Json<ErrorResponse>)> {
    if let Some(cookie) = jar.get("session_id") {
        if let Ok(session_id) = Uuid::parse_str(cookie.value()) {
            if let Err(e) = sessions::end_session(&state, session_id).await {
                tracing::warn!("Failed to end session on logout for session {}: {}", session_id, e);
                return Err(internal_error(e));
            }
        }
    }

    let mut cookie = Cookie::from("session_id");
    cookie.set_path("/");
    Ok((jar.remove(cookie), StatusCode::OK))
}
