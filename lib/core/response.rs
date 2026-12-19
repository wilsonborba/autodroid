use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ApiMessage {
    pub code: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl ApiMessage {
    pub fn new(code: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            text: text.into(),
            details: None,
        }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ApiEnvelope<T> {
    pub message: ApiMessage,
    pub data: T,
}

#[derive(Debug, Clone)]
pub struct ApiResponse<T> {
    pub status: StatusCode,
    pub envelope: ApiEnvelope<T>,
}

impl<T> ApiResponse<T> {
    pub fn with_status(
        status: StatusCode,
        code: impl Into<String>,
        text: impl Into<String>,
        data: T,
    ) -> Self {
        Self {
            status,
            envelope: ApiEnvelope {
                message: ApiMessage::new(code, text),
                data,
            },
        }
    }

    pub fn ok(code: impl Into<String>, text: impl Into<String>, data: T) -> Self {
        Self::with_status(StatusCode::OK, code, text, data)
    }

    pub fn created(code: impl Into<String>, text: impl Into<String>, data: T) -> Self {
        Self::with_status(StatusCode::CREATED, code, text, data)
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.envelope.message = self.envelope.message.with_details(details);
        self
    }
}

impl<T: Serialize> IntoResponse for ApiResponse<T> {
    fn into_response(self) -> Response {
        (self.status, Json(self.envelope)).into_response()
    }
}

#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: String,
    pub text: String,
    pub details: Option<Value>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            status,
            code: code.into(),
            text: text.into(),
            details: None,
        }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn bad_request(code: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, text)
    }

    pub fn unauthorized(code: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, code, text)
    }

    pub fn forbidden(code: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, code, text)
    }

    pub fn not_found(code: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, code, text)
    }

    pub fn conflict(code: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code, text)
    }

    pub fn unprocessable_entity(code: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, code, text)
    }

    pub fn service_unavailable(code: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, code, text)
    }

    pub fn internal(code: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, code, text)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut message = ApiMessage::new(self.code, self.text);
        if let Some(details) = self.details {
            message = message.with_details(details);
        }
        let envelope = ApiEnvelope::<Option<Value>> {
            message,
            data: None,
        };
        let mut response = (self.status, Json(envelope)).into_response();
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        );
        response
    }
}
