use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;

use super::{ApiError, AppState};
use crate::service::process_metrics::{
    ProcessMetricsError, ProcessMetricsQuery, ProcessMetricsReport, report,
};

pub(super) async fn metrics(
    State(state): State<AppState>,
    Query(query): Query<ProcessMetricsQuery>,
) -> Result<Json<ProcessMetricsReport>, ApiError> {
    report(&*state.store, &query, state.clock.now())
        .await
        .map(Json)
        .map_err(|error| match error {
            ProcessMetricsError::Days => ApiError::new(StatusCode::BAD_REQUEST, error.to_string()),
            ProcessMetricsError::Project => ApiError::new(StatusCode::NOT_FOUND, error.to_string()),
            ProcessMetricsError::Store(error) => ApiError::internal(error),
        })
}
