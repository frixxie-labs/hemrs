use metrics::{counter, histogram};
use sqlx::PgPool;
use tokio::sync::{broadcast, mpsc::Receiver};
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

use crate::{
    devices::Device,
    measurements::{
        InsertOutcome, Measurement, MeasurementUpdate, NewMeasurement,
        latest::{LatestMeasurements, MeasurementKey},
    },
    sensors::Sensor,
};

/// Handles inserting new measurements in a background thread
pub async fn run(
    mut rx: Receiver<NewMeasurement>,
    pool: PgPool,
    cache: LatestMeasurements,
    updates: broadcast::Sender<MeasurementUpdate>,
) {
    while let Some(measurement) = rx.recv().await {
        let queue_size = rx.len();
        info!(
            device_id = %measurement.device,
            sensor_id = %measurement.sensor,
            value = measurement.measurement,
            queue_size = queue_size,
            "Received new measurement"
        );

        let start = Instant::now();
        match insert_measurement(measurement, &pool, &cache).await {
            Ok(IngestOutcome::Persisted(update)) => {
                let _ = updates.send(update);
                let elapsed = start.elapsed();
                histogram!("db_insert_duration_seconds").record(elapsed);
                counter!("new_measurements").increment(1);
                info!(
                    duration_ms = elapsed.as_millis() as u64,
                    "Measurement inserted successfully"
                );
            }
            Ok(IngestOutcome::Duplicate) => {
                counter!("duplicate_measurements").increment(1);
                info!("Ignored duplicate measurement");
            }
            Err(e) => {
                let elapsed = start.elapsed();
                histogram!("db_insert_duration_seconds").record(elapsed);
                error!(
                    duration_ms = elapsed.as_millis() as u64,
                    error = %e,
                    "Failed to insert measurement"
                );
            }
        }
    }
}

enum IngestOutcome {
    Persisted(MeasurementUpdate),
    Duplicate,
}

async fn insert_measurement(
    measurement: NewMeasurement,
    pool: &PgPool,
    cache: &LatestMeasurements,
) -> anyhow::Result<IngestOutcome> {
    debug!(
        device_id = %measurement.device,
        sensor_id = %measurement.sensor,
        "Looking up device and sensor"
    );

    let lookup_start = Instant::now();
    let (device, sensor) = tokio::join!(
        Device::read_by_id(pool, measurement.device),
        Sensor::read_by_id(pool, measurement.sensor),
    );
    let device = device?;
    let sensor = sensor?;
    histogram!("device_sensor_lookup_duration_seconds").record(lookup_start.elapsed());

    debug!(
        device_name = %device.name,
        sensor_name = %sensor.name,
        "Resolved device and sensor, updating cache"
    );

    let measurement = measurement.resolve_timestamp(chrono::Utc::now());
    let entry = Measurement {
        value: measurement.measurement,
        timestamp: measurement.timestamp,
        device_name: device.name,
        device_location: device.location,
        sensor_name: sensor.name,
        unit: sensor.unit,
    };

    let measurement_insert_start = Instant::now();
    let outcome = measurement.insert(pool).await?;
    histogram!("measurement_insert_duration_seconds").record(measurement_insert_start.elapsed());
    if outcome == InsertOutcome::Duplicate {
        return Ok(IngestOutcome::Duplicate);
    }

    let cache_insert_start = Instant::now();
    if let Err(error) = cache
        .record(
            pool,
            MeasurementKey {
                device_id: device.id,
                sensor_id: sensor.id,
            },
            entry.clone(),
        )
        .await
    {
        // Persistence succeeded: a cache refresh failure must not suppress its event.
        warn!(%error, device_id = %device.id, sensor_id = %sensor.id, "Measurement persisted but latest cache update failed");
    }
    histogram!("cache_insert_duration_seconds").record(cache_insert_start.elapsed());

    Ok(IngestOutcome::Persisted(MeasurementUpdate {
        device_id: device.id,
        sensor_id: sensor.id,
        measurement: entry,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{devices::DeviceId, sensors::SensorId};
    use crate::{devices::NewDevice, sensors::NewSensor};
    use std::time::Duration;

    async fn setup_device_and_sensor(pool: &PgPool) {
        NewDevice {
            name: "stream-device".to_string(),
            location: "stream-location".to_string(),
            coordinates: None,
        }
        .insert(pool)
        .await
        .unwrap();
        NewSensor {
            name: "stream-sensor".to_string(),
            unit: "C".to_string(),
        }
        .insert(pool)
        .await
        .unwrap();
    }

    #[sqlx::test]
    async fn successful_insert_publishes_measurement_update(pool: PgPool) {
        setup_device_and_sensor(&pool).await;
        let cache = LatestMeasurements::new(8, Duration::from_secs(60));
        let (measurement_tx, measurement_rx) = tokio::sync::mpsc::channel(1);
        let (update_tx, mut update_rx) = broadcast::channel(8);
        let worker = tokio::spawn(run(measurement_rx, pool.clone(), cache.clone(), update_tx));
        let timestamp = chrono::Utc::now();

        measurement_tx
            .send(NewMeasurement {
                timestamp: Some(timestamp),
                device: DeviceId(1),
                sensor: SensorId(1),
                measurement: 23.5,
            })
            .await
            .unwrap();
        drop(measurement_tx);

        let update = tokio::time::timeout(Duration::from_secs(1), update_rx.recv())
            .await
            .unwrap()
            .unwrap();
        worker.await.unwrap();

        assert_eq!(update.device_id, DeviceId(1));
        assert_eq!(update.sensor_id, SensorId(1));
        assert_eq!(update.measurement.timestamp, timestamp);
        assert_eq!(update.measurement.value, 23.5);
        assert_eq!(update.measurement.device_name, "stream-device");
        assert_eq!(update.measurement.sensor_name, "stream-sensor");
        assert_eq!(
            cache
                .read(
                    &pool,
                    MeasurementKey {
                        device_id: DeviceId(1),
                        sensor_id: SensorId(1)
                    }
                )
                .await
                .unwrap()
                .value,
            23.5
        );
        assert_eq!(Measurement::read_all(&pool, 100).await.unwrap().len(), 1);
    }

    #[sqlx::test]
    async fn backfilled_insert_does_not_replace_latest_measurement(pool: PgPool) {
        setup_device_and_sensor(&pool).await;
        let cache = LatestMeasurements::new(8, Duration::from_secs(60));
        let now = chrono::Utc::now();
        for (timestamp, value) in [(now, 23.5), (now - chrono::Duration::hours(1), 8.0)] {
            insert_measurement(
                NewMeasurement {
                    timestamp: Some(timestamp),
                    device: DeviceId(1),
                    sensor: SensorId(1),
                    measurement: value,
                },
                &pool,
                &cache,
            )
            .await
            .unwrap();
        }
        assert_eq!(
            cache
                .read(
                    &pool,
                    MeasurementKey {
                        device_id: DeviceId(1),
                        sensor_id: SensorId(1)
                    }
                )
                .await
                .unwrap()
                .value,
            23.5
        );
        assert_eq!(Measurement::read_all(&pool, 100).await.unwrap().len(), 2);
    }

    #[sqlx::test]
    async fn duplicate_insert_is_not_published_or_cached(pool: PgPool) {
        setup_device_and_sensor(&pool).await;
        let cache = LatestMeasurements::new(8, Duration::from_secs(60));
        let now = chrono::Utc::now();
        let mut updates = Vec::new();
        for value in [23.5, 8.0] {
            let update = insert_measurement(
                NewMeasurement {
                    timestamp: Some(now),
                    device: DeviceId(1),
                    sensor: SensorId(1),
                    measurement: value,
                },
                &pool,
                &cache,
            )
            .await
            .unwrap();
            updates.push(match update {
                IngestOutcome::Persisted(u) => Some(u.measurement.value),
                IngestOutcome::Duplicate => None,
            });
        }
        assert_eq!(updates, vec![Some(23.5), None]);
        let key = MeasurementKey {
            device_id: DeviceId(1),
            sensor_id: SensorId(1),
        };
        assert_eq!(cache.read(&pool, key).await.unwrap().value, 23.5);
    }

    #[sqlx::test]
    async fn backfilled_insert_into_cold_cache_loads_latest_from_history(pool: PgPool) {
        setup_device_and_sensor(&pool).await;
        let now = chrono::Utc::now();
        NewMeasurement {
            timestamp: Some(now),
            device: DeviceId(1),
            sensor: SensorId(1),
            measurement: 23.5,
        }
        .insert(&pool)
        .await
        .unwrap();
        let cache = LatestMeasurements::new(8, Duration::from_secs(60));
        insert_measurement(
            NewMeasurement {
                timestamp: Some(now - chrono::Duration::hours(1)),
                device: DeviceId(1),
                sensor: SensorId(1),
                measurement: 8.0,
            },
            &pool,
            &cache,
        )
        .await
        .unwrap();
        assert_eq!(
            cache
                .read(
                    &pool,
                    MeasurementKey {
                        device_id: DeviceId(1),
                        sensor_id: SensorId(1)
                    }
                )
                .await
                .unwrap()
                .value,
            23.5
        );
    }

    #[sqlx::test]
    async fn insert_succeeds_without_stream_subscribers(pool: PgPool) {
        setup_device_and_sensor(&pool).await;
        let cache = LatestMeasurements::new(8, Duration::from_secs(60));
        let (measurement_tx, measurement_rx) = tokio::sync::mpsc::channel(1);
        let (update_tx, _) = broadcast::channel(8);
        let worker = tokio::spawn(run(measurement_rx, pool.clone(), cache, update_tx));

        measurement_tx
            .send(NewMeasurement {
                timestamp: None,
                device: DeviceId(1),
                sensor: SensorId(1),
                measurement: 8.0,
            })
            .await
            .unwrap();
        drop(measurement_tx);
        worker.await.unwrap();

        assert_eq!(Measurement::read_all(&pool, 100).await.unwrap().len(), 1);
    }
}
