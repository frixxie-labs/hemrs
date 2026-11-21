use axum::{
    Router,
    extract::{MatchedPath, Request, State},
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
};
use metrics::histogram;
use metrics_exporter_prometheus::PrometheusHandle;
use sqlx::Pool;
use tokio::{
    sync::{broadcast, mpsc::Sender},
    time::Instant,
};
use tower::ServiceBuilder;
use tower_http::trace::TraceLayer;
use tracing::{info, instrument};
use utoipa::OpenApi;

use crate::measurements::{MeasurementUpdate, NewMeasurement, latest::LatestMeasurements};

mod devices;
mod error;
mod geo_events;
mod measurement_stream;
mod measurements;
mod ping;
mod sensors;

#[instrument]
pub async fn profile_endpoint(request: Request, next: Next) -> Response {
    let method = request.method().clone().to_string();
    let path = request
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| request.uri().path().to_string());
    info!("Handling {} at {}", method, path);

    let now = Instant::now();

    let labels = [("method", method.clone()), ("path", path.clone())];

    let response = next.run(request).await;

    let elapsed = now.elapsed();

    histogram!("handler", &labels).record(elapsed);

    info!(
        "Finished handling {} at {}, used {} ms",
        method,
        path,
        elapsed.as_millis()
    );
    response
}

pub fn create_router(
    connection: Pool<sqlx::Postgres>,
    metrics_handler: PrometheusHandle,
    cache: LatestMeasurements,
    tx: Sender<NewMeasurement>,
    measurement_updates: broadcast::Sender<MeasurementUpdate>,
) -> Router {
    Router::new()
        .nest("/api", devices::router(connection.clone()))
        .nest("/api", sensors::router(connection.clone()))
        .nest("/api", geo_events::router(connection.clone()))
        .nest(
            "/api",
            measurements::router(connection, cache, tx.clone(), measurement_updates),
        )
        .route("/", post(measurements::store_measurements).with_state(tx))
        .route("/status/ping", get(ping::ping))
        .route("/metrics", get(metrics).with_state(metrics_handler))
        .route("/openapi", get(get_openapi))
        .layer(
            ServiceBuilder::new()
                .layer(TraceLayer::new_for_http())
                .layer(middleware::from_fn(profile_endpoint)),
        )
}

#[utoipa::path(
    get,
    path = "/metrics",
    responses(
        (status = 200, description = "Prometheus metrics in exposition format", body = String),
    )
)]
#[instrument]
async fn metrics(State(handle): State<PrometheusHandle>) -> String {
    handle.render()
}

#[derive(OpenApi)]
#[openapi(
    paths(
        // Metrics and health
        metrics,
        ping::ping,

        // Devices
        devices::fetch_devices,
        devices::fetch_devices_by_id,
        devices::insert_device,
        devices::update_device,
        devices::delete_device,

        // Sensors
        sensors::fetch_sensors,
        sensors::fetch_sensor_by_sensor_id,
        sensors::insert_sensor,
        sensors::update_sensor,
        sensors::delete_sensor,
        sensors::fetch_sensors_by_device_id,

        // Measurements
        measurements::store_measurements,
        measurements::fetch_latest_measurement,
        measurements::fetch_measurements_count,
        measurements::fetch_all_measurements,
        measurements::fetch_measurement_by_device_id,
        measurements::fetch_latest_measurement_by_device_id_and_sensor_id,
        measurements::fetch_measurement_by_device_id_and_sensor_id,
        measurements::fetch_all_latest_measurements,
        measurements::fetch_stats_by_device_id_and_sensor_id,
        measurements::fetch_measurements_by_date_range,
        measurements::fetch_history,
        measurement_stream::stream_measurements,

        // Geo events
        geo_events::store_lightning_strikes,
        geo_events::fetch_lightning_strikes,
        geo_events::store_earthquake,
        geo_events::fetch_earthquakes,
    ),
    components(
        schemas(
            crate::devices::Device,
            crate::devices::NewDevice,
            crate::coordinates::Coordinates,
            crate::sensors::Sensor,
            crate::sensors::NewSensor,
            crate::measurements::Measurement,
            crate::measurements::NewMeasurement,
            crate::measurements::NewMeasurements,
            crate::measurements::history::BucketWidth,
            crate::measurements::history::MeasurementBucket,
            crate::measurements::MeasurementStats,
            crate::measurements::MeasurementUpdate,
            crate::geo_events::lightning::NewLightningStrike,
            crate::geo_events::lightning::NewLightningStrikes,
            crate::geo_events::lightning::LightningStrike,
            crate::geo_events::earthquakes::NewEarthquake,
            crate::geo_events::earthquakes::Earthquake,
            ping::PingResponse,
        )
    ),
    tags(
        (name = "devices", description = "Device management endpoints"),
        (name = "sensors", description = "Sensor management endpoints"),
        (name = "measurements", description = "Measurement data endpoints"),
        (name = "geo_events", description = "Lightning strike and earthquake endpoints"),
        (name = "system", description = "System health and metrics endpoints"),
    )
)]
pub struct ApiDoc;

pub async fn get_openapi() -> String {
    let doc = ApiDoc::openapi();
    serde_json::to_string_pretty(&doc).unwrap()
}

#[cfg(test)]
mod tests {
    #[sqlx::test]
    async fn history_serves_hourly_and_daily_buckets_for_one_series(pool: sqlx::PgPool) {
        use super::*;
        use axum::{
            body::{Body, to_bytes},
            http::Request,
        };
        use tower::ServiceExt;

        sqlx::raw_sql(
            "
            INSERT INTO devices(name, location) VALUES ('test', 'lab');
            INSERT INTO sensors(name, unit) VALUES ('temperature', 'C'), ('other', 'C');
            INSERT INTO measurements(ts, device_id, sensor_id, value) VALUES
               ('2030-01-01 01:10Z', 1, 1, 9), ('2030-01-01 00:05Z', 1, 1, 2),
               ('2030-01-01 00:15Z', 1, 1, 4), ('2030-01-01 00:15Z', 1, 2, 99),
               ('2030-01-02 00:05Z', 1, 1, 100);
        ",
        )
        .execute(&pool)
        .await
        .unwrap();
        let app = create_router(
            pool,
            metrics_exporter_prometheus::PrometheusBuilder::new()
                .build_recorder()
                .handle(),
            LatestMeasurements::new(8, std::time::Duration::from_secs(60)),
            tokio::sync::mpsc::channel(1).0,
            broadcast::channel(1).0,
        );
        let base = "/api/devices/1/sensors/1/measurements/history?start=2030-01-01T00:00:00Z";
        for (resolution, expected) in [
            (
                "hourly",
                serde_json::json!([
                    {"start":"2030-01-01T00:00:00Z","min":2.0,"max":4.0,"avg":3.0,"count":2},
                    {"start":"2030-01-01T01:00:00Z","min":9.0,"max":9.0,"avg":9.0,"count":1}
                ]),
            ),
            (
                "daily",
                serde_json::json!([
                    {"start":"2030-01-01T00:00:00Z","min":2.0,"max":9.0,"avg":5.0,"count":3}
                ]),
            ),
        ] {
            let req = Request::get(format!(
                "{base}&end=2030-01-01T01:00:00Z&resolution={resolution}"
            ))
            .body(Body::empty())
            .unwrap();
            let response = app.clone().oneshot(req).await.unwrap();
            assert_eq!(response.status(), 200);
            let body = to_bytes(response.into_body(), 4096).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                expected
            );
        }
        let reversed = Request::get(format!("{base}&end=2029-01-01T00:00:00Z&resolution=daily"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(app.oneshot(reversed).await.unwrap().status(), 400);
    }

    #[tokio::test]
    async fn path_parameters_appear_in_their_path_template() {
        let doc: serde_json::Value = serde_json::from_str(&super::get_openapi().await).unwrap();
        let misplaced: Vec<String> = doc["paths"]
            .as_object()
            .unwrap()
            .iter()
            .flat_map(|(path, operations)| {
                operations
                    .as_object()
                    .unwrap()
                    .values()
                    .flat_map(|op| op["parameters"].as_array().cloned().unwrap_or_default())
                    .filter(move |p| {
                        p["in"] == "path"
                            && !path.contains(&format!("{{{}}}", p["name"].as_str().unwrap()))
                    })
                    .map(move |p| format!("{path}: {}", p["name"]))
            })
            .collect();
        assert!(misplaced.is_empty(), "{misplaced:?}");
    }

    /// Run `just openapi` to regenerate the committed spec after API changes.
    #[tokio::test]
    async fn committed_openapi_spec_matches_the_code() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../dev_docs/openapi.json");
        let generated = super::get_openapi().await + "\n";
        if std::env::var_os("UPDATE_OPENAPI").is_some() {
            std::fs::write(path, &generated).unwrap();
        }
        let committed = std::fs::read_to_string(path).unwrap_or_default();
        assert!(
            committed == generated,
            "dev_docs/openapi.json is out of date; run `just openapi`"
        );
    }
}
