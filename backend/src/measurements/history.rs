use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use utoipa::ToSchema;

use super::{date_range::DateRange, latest::MeasurementKey};

#[derive(Clone, Copy, Debug, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum BucketWidth {
    Hourly,
    Daily,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct MeasurementBucket {
    start: DateTime<Utc>,
    min: f32,
    max: f32,
    avg: f64,
    count: i64,
}

impl MeasurementBucket {
    pub async fn read(
        pool: &PgPool,
        key: MeasurementKey,
        range: DateRange,
        width: BucketWidth,
    ) -> sqlx::Result<Vec<Self>> {
        macro_rules! buckets {
            ($view:literal) => {
                sqlx::query_as!(
                    MeasurementBucket,
                    r#"SELECT bucket AS "start!", min AS "min!", max AS "max!", avg AS "avg!", count AS "count!" FROM "# +
                    $view +
                    " WHERE device_id = $1 AND sensor_id = $2 AND bucket BETWEEN $3 AND $4 ORDER BY bucket",
                    key.device_id.0, key.sensor_id.0, range.start(), range.end()
                ).fetch_all(pool).await
            };
        }
        match width {
            BucketWidth::Hourly => buckets!("measurements_hourly"),
            BucketWidth::Daily => buckets!("measurements_daily"),
        }
    }
}
