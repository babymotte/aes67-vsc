/*
 *  Copyright (C) 2025 Michael Bachmann
 *
 *  This program is free software: you can redistribute it and/or modify
 *  it under the terms of the GNU Affero General Public License as published by
 *  the Free Software Foundation, either version 3 of the License, or
 *  (at your option) any later version.
 *
 *  This program is distributed in the hope that it will be useful,
 *  but WITHOUT ANY WARRANTY; without even the implied warranty of
 *  MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 *  GNU Affero General Public License for more details.
 *
 *  You should have received a copy of the GNU Affero General Public License
 *  along with this program.  If not, see <https://www.gnu.org/licenses/>.
 */

use std::io;

use crate::{groups::GroupError, routing::RoutingError};
use aes67_rs::error::{ClockCreationError, ClockError, ConfigError, VscApiError};
use aes67_rs_discovery::error::DiscoveryError;
use axum::{http::StatusCode, response::IntoResponse};
use miette::{Diagnostic, Report};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};
use worterbuch::error::WorterbuchAppError;
use worterbuch_client::error::ConnectionError;

#[derive(Error, Debug, Diagnostic)]
pub enum ManagementAgentError {
    #[error("I/O error: {0}")]
    IoError(#[from] io::Error),
    #[error("Worterbuch client error: {0}")]
    WorterbuchClientError(#[from] ConnectionError),
    #[error("Worterbuch error: {0}")]
    WorterbuchError(#[from] WorterbuchAppError),
    #[error("Worterbuch config error: {0}")]
    WbConfigError(#[from] worterbuch::common::error::ConfigError),
    #[error("Failed to parse YAML file {0}: {1}")]
    YamlError(String, serde_yaml::Error),
    #[error("SDP error: {0}")]
    SdpError(#[from] sdp::Error),
    #[error("VSC failed to start: {0}")]
    FailedToStart(Report),
    #[error("VSC is already running")]
    AlreadyRunning,
    #[error("Internal communication error")]
    ChannelError,
    #[error(transparent)]
    VscApiError(#[from] VscApiError),
    #[error("Clock creation error: {0}")]
    ClockCreationError(#[from] ClockCreationError),
    #[error("Clock error: {0}")]
    ClockError(#[from] ClockError),
    #[error(transparent)]
    ConfigError(#[from] ConfigError),
    #[error("I/O Handler error: {0}")]
    IoHandlerError(#[from] IoHandlerError),
    #[error("Discovery error: {0}")]
    DiscoveryError(#[from] DiscoveryError),
    #[error("Invalid routing: {0}")]
    RoutingError(#[from] RoutingError),
    #[error("Invalid channel groups: {0}")]
    GroupError(#[from] GroupError),
}

impl From<oneshot::error::RecvError> for ManagementAgentError {
    fn from(_: oneshot::error::RecvError) -> Self {
        ManagementAgentError::ChannelError
    }
}

impl<T> From<mpsc::error::SendError<T>> for ManagementAgentError {
    fn from(_: mpsc::error::SendError<T>) -> Self {
        ManagementAgentError::ChannelError
    }
}

pub type ManagementAgentResult<T> = Result<T, ManagementAgentError>;

impl IntoResponse for ManagementAgentError {
    fn into_response(self) -> axum::response::Response {
        let err: (StatusCode, String) = self.into();
        err.into_response()
    }
}

impl From<ManagementAgentError> for (StatusCode, String) {
    fn from(e: ManagementAgentError) -> Self {
        match &e {
            ManagementAgentError::IoError(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            ManagementAgentError::WorterbuchClientError(e) => {
                (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
            }
            ManagementAgentError::WorterbuchError(e) => {
                (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
            }
            ManagementAgentError::WbConfigError(e) => {
                (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
            }
            ManagementAgentError::YamlError(_, e) => {
                (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
            }
            ManagementAgentError::SdpError(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            ManagementAgentError::FailedToStart(e) => {
                (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
            }
            ManagementAgentError::AlreadyRunning => (StatusCode::BAD_REQUEST, e.to_string()),
            ManagementAgentError::ChannelError => {
                (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
            }
            ManagementAgentError::VscApiError(e) => {
                (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
            }
            ManagementAgentError::ClockCreationError(e) => {
                (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
            }
            ManagementAgentError::ClockError(e) => {
                (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
            }
            ManagementAgentError::ConfigError(ConfigError::SdpUnavailable(_)) => {
                (StatusCode::BAD_GATEWAY, e.to_string())
            }
            ManagementAgentError::ConfigError(
                ConfigError::InvalidSdp(_) | ConfigError::UnsupportedSampleFormat(_),
            ) => (StatusCode::BAD_REQUEST, e.to_string()),
            ManagementAgentError::ConfigError(e) => {
                (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
            }
            ManagementAgentError::IoHandlerError(e) => {
                (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
            }
            ManagementAgentError::DiscoveryError(e) => {
                (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
            }
            ManagementAgentError::RoutingError(_) => (StatusCode::BAD_REQUEST, e.to_string()),
            ManagementAgentError::GroupError(_) => (StatusCode::BAD_REQUEST, e.to_string()),
        }
    }
}

pub trait LogError<T, E> {
    fn log_error(self, context: &'static str) -> Result<T, E>;
}

impl<T, E> LogError<T, E> for Result<T, E>
where
    E: std::fmt::Debug + std::fmt::Display,
{
    fn log_error(self, context: &'static str) -> Result<T, E> {
        match &self {
            Ok(_) => {}
            Err(e) => {
                tracing::error!("{}: {}", context, e);
            }
        }
        self
    }
}

#[derive(Error, Debug, Diagnostic)]
#[error("{0}")]
pub struct IoHandlerError(Report);

impl From<Report> for IoHandlerError {
    fn from(report: Report) -> Self {
        IoHandlerError(report)
    }
}

pub type IoHandlerResult<T> = Result<T, IoHandlerError>;
