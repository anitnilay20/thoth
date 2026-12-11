//! Engine logos embedded in the wasm, shown as tiles in the connection picker.
//!
//! These are simple placeholders — swap them for real brand logos by replacing
//! the PNGs under `assets/icons/` (the host decodes the bytes via egui's image
//! loaders, so no filesystem access is involved).

use crate::db::Engine;

const POSTGRES: &[u8] = include_bytes!("../assets/icons/postgres.png");
const MYSQL: &[u8] = include_bytes!("../assets/icons/mysql.png");
const ELASTICSEARCH: &[u8] = include_bytes!("../assets/icons/elasticsearch.png");
const DUCKDB: &[u8] = include_bytes!("../assets/icons/duckdb.svg");
const SQLITE: &[u8] = include_bytes!("../assets/icons/sqlite.svg");
const MONGODB: &[u8] = include_bytes!("../assets/icons/mongodb.svg");
const KAFKA: &[u8] = include_bytes!("../assets/icons/kafka.svg");
const BIGQUERY: &[u8] = include_bytes!("../assets/icons/bigquery.svg");
const SNOWFLAKE: &[u8] = include_bytes!("../assets/icons/snowflake.svg");

/// The logo `(cache-uri, bytes)` for an engine — feeds a `ListItemPrefix::Image`.
pub(crate) fn engine_logo(e: Engine) -> (&'static str, &'static [u8]) {
    match e {
        Engine::Postgres => ("bytes://seshat/postgres", POSTGRES),
        Engine::Mysql => ("bytes://seshat/mysql", MYSQL),
        Engine::Clickhouse => ("bytes://seshat/clickhouse", POSTGRES),
        Engine::Elasticsearch => ("bytes://seshat/elasticsearch", ELASTICSEARCH),
        Engine::DuckDB => ("bytes://seshat/duckdb.svg", DUCKDB),
        Engine::SQLite => ("bytes://seshat/sqlite.svg", SQLITE),
        Engine::MongoDb => ("bytes://seshat/mongodb.svg", MONGODB),
        Engine::Kafka => ("bytes://seshat/kafka.svg", KAFKA),
        Engine::BigQuery => ("bytes://seshat/bigquery.svg", BIGQUERY),
        Engine::Snowflake => ("bytes://seshat/snowflake.svg", SNOWFLAKE),
        Engine::Redis => ("bytes://seshat/redis", ELASTICSEARCH),
    }
}
