//! Comprehensive error handling for the integrated Kafka server.
//!
//! This module provides robust error handling, recovery, and logging
//! to ensure operational excellence and reliability.

use std::io;
use tracing::{error, warn, info, debug};
use thiserror::Error;

/// Stable marker identifying a pre-authentication rejection as it travels
/// through `chronik_common::Error` (which erases the type) back to
/// [`ErrorHandler::from_anyhow`]. Changing this string decouples the gate from
/// its wire error code, so keep it in sync with `connection.rs`.
pub const AUTH_REQUIRED_MARKER: &str = "SASL authentication required";

/// Marker for an ACL denial on a consumer group, carried the same way.
///
/// The connection's error path answers it in the failed API's own response
/// (`error_response::build`), with the code on each group, topic or partition.
pub const GROUP_AUTH_DENIED_MARKER: &str = "group authorization failed";

/// Comprehensive error type for the integrated server
#[derive(Error, Debug)]
pub enum ServerError {
    #[error("IO error: {0}")]
    Io(#[from] io::Error),
    
    #[error("Topic not found: {topic}")]
    TopicNotFound { topic: String },
    
    #[error("Controller not available")]
    ControllerNotAvailable,
    
    /// A request arrived on a connection that has not completed SASL
    /// authentication, on a server where authentication is required.
    #[error("{}: {0}", AUTH_REQUIRED_MARKER)]
    AuthenticationRequired(String),

    /// An ACL denied the principal access to a consumer group.
    #[error("{}: {0}", GROUP_AUTH_DENIED_MARKER)]
    GroupAuthorizationFailed(String),

    /// A request this broker does not serve: an API or version it does not
    /// advertise, or one it advertises but does not implement
    /// (chronik-protocol's `UNSUPPORTED_VERSION_MARKER`).
    #[error("{0}")]
    UnsupportedVersion(String),

    #[error("Internal server error: {0}")]
    Internal(String),
}

/// Kafka protocol error codes
#[derive(Debug, Clone, Copy)]
#[repr(i16)]
pub enum ErrorCode {
    UnknownTopicOrPartition = 3,
    CoordinatorNotAvailable = 15,
    GroupAuthorizationFailed = 30,
    IllegalSaslState = 34,
    UnsupportedVersion = 35,
    KafkaStorageError = 56,
}

impl ErrorCode {
    /// Convert to i16 for wire protocol
    pub fn to_i16(self) -> i16 {
        self as i16
    }
    
}

/// Error handler with recovery strategies
#[derive(Default)]
pub struct ErrorHandler;

impl ErrorHandler {
    /// Create a new error handler
    pub fn new() -> Self {
        Self
    }
    
    /// Handle a server error with appropriate logging and recovery
    pub async fn handle_error(&self, error: ServerError, context: &str) -> ErrorRecovery {
        // Log the error with appropriate level
        match &error {
            ServerError::Io(e) if e.kind() == io::ErrorKind::WouldBlock => {
                debug!("Non-blocking IO would block in {}: {}", context, e);
                ErrorRecovery::Retry
            }
            ServerError::Io(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                info!("Client disconnected in {}: {}", context, e);
                ErrorRecovery::CloseConnection
            }
            ServerError::TopicNotFound { topic } => {
                warn!("Topic not found in {}: {}", context, topic);
                ErrorRecovery::ReturnError(ErrorCode::UnknownTopicOrPartition)
            }
            ServerError::ControllerNotAvailable => {
                warn!("Controller not available in {}", context);
                ErrorRecovery::ReturnError(ErrorCode::CoordinatorNotAvailable)
            }
            ServerError::AuthenticationRequired(msg) => {
                warn!("Rejected unauthenticated request in {}: {}", context, msg);
                ErrorRecovery::ReturnError(ErrorCode::IllegalSaslState)
            }
            ServerError::GroupAuthorizationFailed(msg) => {
                warn!("Rejected unauthorized group access in {}: {}", context, msg);
                ErrorRecovery::ReturnError(ErrorCode::GroupAuthorizationFailed)
            }
            ServerError::UnsupportedVersion(msg) => {
                warn!("Unsupported request in {}: {}", context, msg);
                ErrorRecovery::ReturnError(ErrorCode::UnsupportedVersion)
            }
            ServerError::Internal(msg) => {
                error!("Internal server error in {}: {}", context, msg);
                ErrorRecovery::ReturnError(ErrorCode::KafkaStorageError)
            }
            _ => {
                error!("Unhandled error in {}: {}", context, error);
                ErrorRecovery::ReturnError(ErrorCode::KafkaStorageError)
            }
        }
    }
    
    /// Convert a generic error to ServerError
    pub fn from_anyhow(error: anyhow::Error) -> ServerError {
        // Try to downcast to known error types
        if let Some(io_error) = error.downcast_ref::<io::Error>() {
            return ServerError::Io(io::Error::new(io_error.kind(), error.to_string()));
        }

        // Check for chronik-specific errors
        let error_string = error.to_string();

        // The pre-authentication gate reports through chronik_common::Error, which
        // reaches here only as a string. Match the marker first so an
        // unauthenticated request yields ILLEGAL_SASL_STATE rather than being
        // swallowed by the generic Internal fallback below.
        if error_string.contains(AUTH_REQUIRED_MARKER) {
            return ServerError::AuthenticationRequired(error_string);
        }
        if error_string.contains(GROUP_AUTH_DENIED_MARKER) {
            return ServerError::GroupAuthorizationFailed(error_string);
        }
        if error_string.contains(chronik_protocol::handler::UNSUPPORTED_VERSION_MARKER) {
            return ServerError::UnsupportedVersion(error_string);
        }

        if (error_string.contains("topic") || error_string.contains("Topic"))
            && (error_string.contains("not found") || error_string.contains("does not exist")) {
                return ServerError::TopicNotFound { 
                    topic: extract_topic_name(&error_string).unwrap_or_default() 
                };
            }
        
        if error_string.contains("controller") || error_string.contains("Controller") {
            return ServerError::ControllerNotAvailable;
        }
        
        // Default to internal error
        ServerError::Internal(error.to_string())
    }
}

/// Error recovery strategy
#[derive(Debug, Clone)]
pub enum ErrorRecovery {
    /// Retry the operation
    Retry,
    /// Return error response to client
    ReturnError(ErrorCode),
    /// Close the connection
    CloseConnection,
}

/// Extract topic name from error message
fn extract_topic_name(error_msg: &str) -> Option<String> {
    // Simple extraction - look for quoted strings or specific patterns
    if let Some(start) = error_msg.find('"') {
        if let Some(end) = error_msg[start + 1..].find('"') {
            return Some(error_msg[start + 1..start + 1 + end].to_string());
        }
    }
    
    if let Some(pos) = error_msg.find("topic ") {
        let topic_part = &error_msg[pos + 6..];
        if let Some(end) = topic_part.find(' ') {
            return Some(topic_part[..end].to_string());
        }
    }
    
    None
}

/// Middleware for connection error handling
pub async fn handle_connection_error(
    error: io::Error,
    addr: std::net::SocketAddr,
) {
    match error.kind() {
        io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe => {
            debug!("Client {} disconnected", addr);
        }
        io::ErrorKind::TimedOut => {
            warn!("Connection timeout for client {}", addr);
        }
        _ => {
            error!("Connection error for client {}: {}", addr, error);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_error_code_conversion() {
        assert_eq!(ErrorCode::UnknownTopicOrPartition.to_i16(), 3);
    }
    
    #[test]
    fn test_extract_topic_name() {
        assert_eq!(
            extract_topic_name("Topic \"test-topic\" not found"),
            Some("test-topic".to_string())
        );
        assert_eq!(
            extract_topic_name("Unknown topic my-topic in request"),
            Some("my-topic".to_string())
        );
    }
    
    #[tokio::test]
    async fn test_error_handler() {
        let handler = ErrorHandler::new();
        
        let error = ServerError::TopicNotFound { 
            topic: "test".to_string() 
        };
        
        let recovery = handler.handle_error(error, "test context").await;
        
        match recovery {
            ErrorRecovery::ReturnError(code) => {
                assert_eq!(code.to_i16(), ErrorCode::UnknownTopicOrPartition.to_i16());
            }
            _ => panic!("Expected ReturnError recovery"),
        }
    }
}
