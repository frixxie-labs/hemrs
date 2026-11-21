use metrics::{counter, gauge};
use sqlx::PgPool;
use tracing::{debug, error, info};

use crate::{
    devices::Device,
    measurements::{
        Measurement,
        latest::{LatestMeasurements, MeasurementKey},
    },
};

/// Updates metrics in background
pub async fn update_metrics(pool: &PgPool, cache: &LatestMeasurements) {
    loop {
        if let Err(error) = update_metrics_once(pool, cache).await {
            error!(%error, "Metrics update failed; retrying next interval");
        }
        tokio::time::sleep(tokio::time::Duration::from_secs(10)).await;
    }
}

/// Gauges are only published for measurements newer than this, so silent sensors drop out.
const METRICS_FRESHNESS: chrono::Duration = chrono::Duration::seconds(300);

type GaugeLabels = [(&'static str, String); 4];

fn measurement_gauge(
    now: chrono::DateTime<chrono::Utc>,
    measurement: Measurement,
) -> Option<(GaugeLabels, f32)> {
    (now - measurement.timestamp <= METRICS_FRESHNESS).then(|| {
        let labels = [
            ("device_name", measurement.device_name),
            ("device_location", measurement.device_location),
            ("sensor_name", measurement.sensor_name),
            ("unit", measurement.unit),
        ];
        (labels, measurement.value)
    })
}

async fn update_metrics_once(pool: &PgPool, cache: &LatestMeasurements) -> anyhow::Result<()> {
    let now = chrono::Utc::now();
    for key in MeasurementKey::read_all(pool).await? {
        let measurement = cache.read(pool, key).await?;
        if let Some((labels, value)) = measurement_gauge(now, measurement) {
            gauge!("measurements", &labels).set(value);
        }
    }
    counter!("hemrs_pg_pool_size").absolute(pool.size() as u64);
    counter!("hemrs_cache_size").absolute(cache.entry_count());
    Ok(())
}

pub async fn refresh_views(pool: &PgPool) {
    loop {
        debug!("Refreshing view");
        let delay = match Device::refresh_device_sensors_view(pool).await {
            Ok(()) => {
                info!("View refreshed successfully");
                6000
            }
            Err(error) => {
                error!(%error, "View refresh failed; retrying in 10 seconds");
                10
            }
        };
        tokio::time::sleep(tokio::time::Duration::from_secs(delay)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn measurement_at(timestamp: chrono::DateTime<chrono::Utc>) -> Measurement {
        Measurement {
            timestamp,
            value: 1.0,
            unit: "C".to_string(),
            device_name: "device".to_string(),
            device_location: "location".to_string(),
            sensor_name: "sensor".to_string(),
        }
    }

    #[quickcheck_macros::quickcheck]
    fn gauge_is_emitted_only_for_measurements_within_freshness_window(age_seconds: i32) -> bool {
        let now = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let age = chrono::Duration::seconds(i64::from(age_seconds));
        let gauge = measurement_gauge(now, measurement_at(now - age));
        gauge.is_some() == (age <= METRICS_FRESHNESS)
    }

    #[test]
    fn gauge_labels_describe_the_measurement_source() {
        let now = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let (labels, value) = measurement_gauge(now, measurement_at(now)).unwrap();
        assert_eq!(value, 1.0);
        assert_eq!(
            labels,
            [
                ("device_name", "device".to_string()),
                ("device_location", "location".to_string()),
                ("sensor_name", "sensor".to_string()),
                ("unit", "C".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn maintenance_tasks_remain_running_after_database_errors() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgresql://unused:unused@localhost/unused")
            .unwrap();
        pool.close().await;
        let cache = LatestMeasurements::new(8, Duration::from_secs(60));
        assert!(update_metrics_once(&pool, &cache).await.is_err());
        let metrics_pool = pool.clone();
        let mut metrics_task =
            tokio::spawn(async move { update_metrics(&metrics_pool, &cache).await });
        let mut refresh_task = tokio::spawn(async move { refresh_views(&pool).await });
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut metrics_task)
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut refresh_task)
                .await
                .is_err()
        );
        metrics_task.abort();
        refresh_task.abort();
        assert!(metrics_task.await.unwrap_err().is_cancelled());
        assert!(refresh_task.await.unwrap_err().is_cancelled());
    }
}
