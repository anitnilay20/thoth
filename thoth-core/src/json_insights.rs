//! Intelligent JSON analysis, schema inference, anomaly detection,
//! relationship mapping, and natural-language to SQL translation (issue #15).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// Per-field statistical summary.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FieldStats {
    pub path: String,
    pub total: usize,
    pub non_null: usize,
    pub distinct_count: usize,
    pub observed_types: Vec<String>,
    pub min_num: Option<f64>,
    pub max_num: Option<f64>,
    pub mean_num: Option<f64>,
}

/// Detected anomaly in sampled JSON records.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Anomaly {
    pub field: String,
    pub kind: String,
    pub detail: String,
}

/// Inferred relationship (e.g. `*_id` foreign-key candidate or nested entity).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Relationship {
    pub field: String,
    pub target_entity: String,
    pub confidence: String,
}

/// Complete analysis report for a JSON array or NDJSON sample.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JsonInsightsReport {
    pub record_count: usize,
    pub schema: Value,
    pub fields: Vec<FieldStats>,
    pub anomalies: Vec<Anomaly>,
    pub relationships: Vec<Relationship>,
}

/// Analyze a slice of JSON records into a schema, field stats, anomalies, and relationships.
pub fn analyze_records(records: &[Value]) -> JsonInsightsReport {
    let schema = infer_json_schema(records);
    let mut acc: BTreeMap<String, FieldAccum> = BTreeMap::new();

    for rec in records {
        if let Some(obj) = rec.as_object() {
            for (k, v) in obj {
                let entry = acc.entry(k.clone()).or_default();
                entry.observe(v);
            }
        }
    }

    let total = records.len();
    let mut fields = Vec::with_capacity(acc.len());
    let mut anomalies = Vec::new();
    let mut relationships = Vec::new();

    for (path, a) in acc {
        let mean_num = if a.numbers.is_empty() {
            None
        } else {
            Some(a.numbers.iter().sum::<f64>() / a.numbers.len() as f64)
        };
        let min_num = a.numbers.iter().copied().reduce(f64::min);
        let max_num = a.numbers.iter().copied().reduce(f64::max);

        if a.types.len() > 1 {
            anomalies.push(Anomaly {
                field: path.clone(),
                kind: "mixed_types".to_string(),
                detail: format!(
                    "Observed {} types: {}",
                    a.types.len(),
                    a.types.iter().cloned().collect::<Vec<_>>().join(", ")
                ),
            });
        }

        if let Some(mean) = mean_num
            && a.numbers.len() >= 4
        {
            let var =
                a.numbers.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / a.numbers.len() as f64;
            let std = var.sqrt();
            if std > 0.0 {
                for &x in &a.numbers {
                    if (x - mean).abs() / std > 3.0 {
                        anomalies.push(Anomaly {
                            field: path.clone(),
                            kind: "numeric_outlier".to_string(),
                            detail: format!("Value {x} is >3σ from mean {mean:.2}"),
                        });
                        break;
                    }
                }
            }
        }

        if let Some(target) = path.strip_suffix("_id").filter(|s| !s.is_empty()) {
            relationships.push(Relationship {
                field: path.clone(),
                target_entity: target.to_string(),
                confidence: "high".to_string(),
            });
        } else if path.ends_with("Id") && path.len() > 2 {
            let target = &path[..path.len() - 2];
            relationships.push(Relationship {
                field: path.clone(),
                target_entity: target.to_string(),
                confidence: "medium".to_string(),
            });
        }

        fields.push(FieldStats {
            path,
            total,
            non_null: a.non_null,
            distinct_count: a.distinct.len(),
            observed_types: a.types.into_iter().collect(),
            min_num,
            max_num,
            mean_num,
        });
    }

    JsonInsightsReport {
        record_count: records.len(),
        schema,
        fields,
        anomalies,
        relationships,
    }
}

#[derive(Default)]
struct FieldAccum {
    non_null: usize,
    types: BTreeSet<String>,
    distinct: BTreeSet<String>,
    numbers: Vec<f64>,
}

impl FieldAccum {
    fn observe(&mut self, v: &Value) {
        if !v.is_null() {
            self.non_null += 1;
        }
        self.types.insert(json_type(v).to_string());
        if self.distinct.len() < 1000 {
            self.distinct.insert(v.to_string());
        }
        if let Some(n) = v.as_f64() {
            self.numbers.push(n);
        }
    }
}

fn json_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Infer a JSON Schema (Draft 2020-12) from a sample of JSON records.
pub fn infer_json_schema(records: &[Value]) -> Value {
    let mut record_types = BTreeSet::new();
    let mut object_count = 0;
    let mut fields: BTreeMap<&str, (usize, BTreeSet<&str>)> = BTreeMap::new();

    for rec in records {
        record_types.insert(json_type(rec));
        if let Some(obj) = rec.as_object() {
            object_count += 1;
            for (k, v) in obj {
                let (count, types) = fields.entry(k).or_default();
                *count += 1;
                types.insert(json_type(v));
            }
        }
    }

    // Keep the default object schema when there is no sample to infer from.
    if records.is_empty() {
        record_types.insert("object");
    }

    let mut properties = Map::new();
    let mut required = Vec::new();
    for (key, (count, types)) in fields {
        // `required` checks key presence in objects, even when the value is null.
        if count == object_count {
            required.push(key);
        }
        properties.insert(key.to_owned(), json!({ "type": schema_type(types) }));
    }

    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": schema_type(record_types),
        "properties": properties,
        "required": required,
    })
}

fn schema_type(types: BTreeSet<&str>) -> Value {
    if types.len() == 1 {
        json!(types.first())
    } else {
        json!(types)
    }
}

/// Translate a natural-language question (e.g. `"show me all users from California"`,
/// `"count where total > 100"`, `"top 10 by score"`) into an executable DuckDB SQL query.
pub fn nl_to_sql(table: &str, question: &str, known_columns: &[String]) -> String {
    let q = question.trim();
    let quoted_table = format!("\"{}\"", table.replace('"', "\"\""));

    let mut limit = 100usize;
    let mut order_by = String::new();
    let words = question_words(q);
    let mut location = None;
    let mut comparison = None;
    let mut terms = Vec::new();
    let mut ranking_end = 0;
    let mut rest = q;
    for (i, w) in words.iter().enumerate() {
        // Track byte offsets in the original question so location literals keep their spacing.
        let offset = q.len() - rest.len();
        rest = rest[w.len()..].trim_start();
        // A matched column such as "Total From Sales" is a single identifier.
        if i < ranking_end {
            continue;
        }
        terms.push(*w);
        if w.eq_ignore_ascii_case("from") && location.is_none() {
            location = Some(q.len() - rest.len()..q.len());
        }
        if w.eq_ignore_ascii_case("where") && comparison.is_none() {
            comparison = Some(terms.len());
            if let Some(range) = &mut location {
                range.end = range.end.min(offset);
            }
        }
        if let Some(n) = query_limit(&words[i..]) {
            let tail = &words[i + 2..];
            let has_unit = tail.first().is_some_and(|word| {
                [
                    "row", "rows", "record", "records", "result", "results", "item", "items",
                ]
                .iter()
                .any(|unit| {
                    word.trim_end_matches(['?', '.', ','])
                        .eq_ignore_ascii_case(unit)
                })
            });
            if let Some(range) = &mut location
                && range.contains(&offset)
            {
                // Keep numeric phrases such as "Top 5 Ranch" inside a location.
                if offset == range.start
                    || !has_unit
                        && tail.first().is_some_and(|next| {
                            !next.eq_ignore_ascii_case("by") && !next.eq_ignore_ascii_case("where")
                        })
                {
                    continue;
                }
                range.end = offset;
            }
            limit = n;
            if w.eq_ignore_ascii_case("top")
                && let [by, fields @ ..] = &tail[usize::from(has_unit)..]
                && by.eq_ignore_ascii_case("by")
                && let Some((column, consumed)) = ranking_column(fields, known_columns)
            {
                ranking_end = words.len() - fields.len() + consumed;
                // In "top 2 by score > 5" the ranking field also starts the comparison.
                if fields
                    .get(consumed)
                    .is_some_and(|op| comparison_operator(op).is_some())
                {
                    comparison.get_or_insert(terms.len());
                    terms.push(column);
                }
                order_by = format!(" ORDER BY \"{}\" DESC", column.replace('"', "\"\""));
            }
        }
    }

    let mut filters = Vec::new();
    if let Some(range) = location
        && let Some(cond) = location_filter(&q[range], known_columns)
    {
        filters.push(cond);
    }
    if (comparison.is_some() || filters.is_empty())
        && let Some(cond) = extract_where_clause(&terms[comparison.unwrap_or(0)..], known_columns)
    {
        filters.push(cond);
    }
    let predicate = if filters.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", filters.join(" AND "))
    };
    if words
        .first()
        .is_some_and(|w| w.eq_ignore_ascii_case("count"))
        || terms
            .windows(2)
            .any(|w| w[0].eq_ignore_ascii_case("how") && w[1].eq_ignore_ascii_case("many"))
    {
        return format!("SELECT COUNT(*) AS count FROM {quoted_table}{predicate}");
    }
    format!("SELECT * FROM {quoted_table}{predicate}{order_by} LIMIT {limit}")
}

// Keep quoted phrases intact so words inside a literal cannot start a clause.
fn question_words(mut q: &str) -> Vec<&str> {
    let mut words: Vec<&str> = Vec::new();
    while let Some(first) = q.chars().next() {
        let mut start = 0;
        // An apostrophe inside an unquoted value (Rock 'n Roll) isn't an opening quote.
        let starts_value = words.last().is_none_or(|word| {
            word.eq_ignore_ascii_case("from")
                || word.eq_ignore_ascii_case("by")
                || word.eq_ignore_ascii_case("where")
                || comparison_operator(word).is_some()
        });
        if first == '"' || (first == '\'' && starts_value) {
            for (i, _) in q.match_indices(first).skip(1) {
                let end = i + first.len_utf8();
                if q[end..]
                    .chars()
                    .next()
                    .is_none_or(|c| c.is_whitespace() || matches!(c, ',' | '.' | '?'))
                {
                    start = end;
                    break;
                }
            }
        }
        let end = q[start..]
            .find(char::is_whitespace)
            .map_or(q.len(), |i| start + i);
        words.push(&q[..end]);
        q = q[end..].trim_start();
    }
    words
}

fn query_limit(words: &[&str]) -> Option<usize> {
    let [keyword, value, ..] = words else {
        return None;
    };
    if keyword.eq_ignore_ascii_case("top") || keyword.eq_ignore_ascii_case("limit") {
        value.trim_end_matches(['?', '.', ',']).parse().ok()
    } else {
        None
    }
}

fn known_column<'a>(columns: &'a [String], name: &str) -> Option<&'a str> {
    columns
        .iter()
        .find(|col| !col.is_empty() && col.eq_ignore_ascii_case(name))
        .map(String::as_str)
}

fn ranking_column<'a>(words: &[&str], columns: &'a [String]) -> Option<(&'a str, usize)> {
    let mut best = None;
    let mut field = String::new();
    let max_len = columns.iter().map(String::len).max()?;
    for (i, word) in words.iter().enumerate() {
        if i > 0 {
            if field.len() >= max_len {
                break;
            }
            field.push(' ');
        }
        field.push_str(word);
        let trimmed = field.trim_end_matches(['?', '.', ',']);
        // A clause can also be part of a longer name, such as "Score Limit 2".
        let tail = &words[i + 1..];
        let ends_field = tail.first().is_none_or(|next| {
            next.eq_ignore_ascii_case("where")
                || next.eq_ignore_ascii_case("from")
                || comparison_operator(next).is_some()
                || query_limit(tail).is_some()
        });
        if ends_field
            && let Some(column) =
                known_column(columns, &field).or_else(|| known_column(columns, trimmed))
        {
            best = Some((column, i + 1));
        } else if i == 0
            && let Some(name) = unquote(trimmed)
        {
            best = known_column(columns, name).map(|column| (column, 1));
        }
    }
    best
}

fn unquote(value: &str) -> Option<&str> {
    let delimiter = value.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
    value.strip_prefix(delimiter)?.strip_suffix(delimiter)
}

fn location_filter(value: &str, known_columns: &[String]) -> Option<String> {
    let value = value.trim();
    let value = unquote(value.trim_end_matches(['?', '.', ','])).unwrap_or_else(|| {
        value
            .trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != ' ')
            .trim()
    });
    if value.is_empty() {
        return None;
    }
    let column = known_columns.iter().find(|column| {
        ["state", "city", "country", "region", "location"]
            .iter()
            .any(|name| column.eq_ignore_ascii_case(name))
    })?;
    let escaped = value.replace('\'', "''");
    Some(format!("\"{}\" = '{escaped}'", column.replace('"', "\"\"")))
}

fn comparison_operator(word: &str) -> Option<&'static str> {
    match word.to_ascii_lowercase().as_str() {
        "=" | "is" | "equals" => Some("="),
        ">" | "above" | "greater" => Some(">"),
        "<" | "below" | "less" => Some("<"),
        ">=" => Some(">="),
        "<=" => Some("<="),
        _ => None,
    }
}

fn extract_where_clause(tokens: &[&str], known_columns: &[String]) -> Option<String> {
    for triple in tokens.windows(3) {
        let Some(sql_op) = comparison_operator(triple[1]) else {
            continue;
        };
        let trimmed = triple[0].trim_matches(|ch: char| !ch.is_alphanumeric() && ch != '_');
        if let Some(col_name) =
            known_column(known_columns, triple[0]).or_else(|| known_column(known_columns, trimmed))
        {
            let raw_val = triple[2].trim_matches(['\'', '"', ',']);
            let rhs = if raw_val.parse::<f64>().is_ok() {
                raw_val.to_string()
            } else {
                format!("'{}'", raw_val.replace('\'', "''"))
            };
            return Some(format!(
                "\"{}\" {sql_op} {rhs}",
                col_name.replace('"', "\"\"")
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infers_schema_anomalies_and_relationships() {
        let mut records: Vec<Value> = (0..15)
            .map(|i| json!({ "user_id": i, "state": "California", "amount": 10.0 + i as f64 }))
            .collect();
        records.push(json!({ "user_id": 99, "state": "Nevada", "amount": 10000.0 }));

        let report = analyze_records(&records);
        assert_eq!(report.record_count, 16);
        assert_eq!(report.schema["type"], json!("object"));
        assert!(
            report
                .relationships
                .iter()
                .any(|r| r.field == "user_id" && r.target_entity == "user")
        );
        assert!(
            report
                .anomalies
                .iter()
                .any(|a| a.field == "amount" && a.kind == "numeric_outlier")
        );
    }

    #[test]
    fn schema_distinguishes_null_values_from_missing_fields() {
        let records = [
            json!({"name": "Ada", "alias": "A", "note": null, "age": 35}),
            json!({"name": null, "alias": null, "note": null}),
            json!({"name": "Lin", "note": null}),
        ];

        let schema = analyze_records(&records).schema;
        assert_eq!(schema["required"], json!(["name", "note"]));
        assert_eq!(
            schema["properties"]["name"]["type"],
            json!(["null", "string"])
        );
        assert_eq!(
            schema["properties"]["alias"]["type"],
            json!(["null", "string"])
        );
        assert_eq!(schema["properties"]["note"]["type"], "null");
        assert_eq!(schema["properties"]["age"]["type"], "integer");
    }

    #[test]
    fn schema_includes_non_object_records() {
        let schema =
            infer_json_schema(&[json!({"id": 1}), json!(null), json!(42), json!({"id": 2})]);
        assert_eq!(schema["type"], json!(["integer", "null", "object"]));
        assert_eq!(schema["required"], json!(["id"]));
        assert_eq!(schema["properties"]["id"]["type"], "integer");

        assert_eq!(infer_json_schema(&[json!(false)])["type"], "boolean");
        assert_eq!(infer_json_schema(&[])["type"], "object");
    }

    #[test]
    fn translates_natural_language_to_sql() {
        let cols = vec!["name".to_string(), "state".to_string(), "total".to_string()];
        let sql1 = nl_to_sql("users", "show me all users from California", &cols);
        assert_eq!(
            sql1,
            r#"SELECT * FROM "users" WHERE "state" = 'California' LIMIT 100"#
        );

        let sql2 = nl_to_sql("orders", "count orders where total > 100", &cols);
        assert_eq!(
            sql2,
            r#"SELECT COUNT(*) AS count FROM "orders" WHERE "total" > 100"#
        );
    }

    #[test]
    fn top_by_returns_the_highest_scores_before_limiting() {
        let db = duckdb::Connection::open_in_memory().unwrap();
        db.execute_batch(
            r#"CREATE TABLE players (score INTEGER, total INTEGER, "Total Score" INTEGER);
               INSERT INTO players VALUES (12, 4, 2), (35, 3, 1), (98, 2, 3), (70, 1, 4);"#,
        )
        .unwrap();

        let sql = nl_to_sql("players", "top 2 by score", &["score".into()]);
        let mut stmt = db.prepare(&sql).unwrap();
        let scores = stmt
            .query_map([], |row| row.get::<_, i32>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(scores, [98, 70]);

        let cols = vec!["total".into(), "Total Score".into()];
        let sql = nl_to_sql("players", "top 1 by total score", &cols);
        let winner: i32 = db.query_row(&sql, [], |row| row.get(0)).unwrap();
        assert_eq!(winner, 70);
    }

    #[test]
    fn top_by_never_resolves_punctuation_to_an_empty_column() {
        assert_eq!(
            nl_to_sql("players", "top 2 by ?", &["".into(), "score".into()]),
            r#"SELECT * FROM "players" LIMIT 2"#
        );
        assert_eq!(
            nl_to_sql("players", "top 2 by ?", &["".into(), "?".into()]),
            r#"SELECT * FROM "players" ORDER BY "?" DESC LIMIT 2"#
        );
    }

    #[test]
    fn location_ends_before_a_trailing_top_or_limit_clause() {
        let cols = vec!["state".into(), "score".into()];
        assert_eq!(
            nl_to_sql("users", "users from California top 3 by score", &cols),
            r#"SELECT * FROM "users" WHERE "state" = 'California' ORDER BY "score" DESC LIMIT 3"#
        );
        assert_eq!(
            nl_to_sql("users", "users from New York, LIMIT 2", &cols),
            r#"SELECT * FROM "users" WHERE "state" = 'New York' LIMIT 2"#
        );
        assert_eq!(
            nl_to_sql("users", "users from Round Top", &cols),
            r#"SELECT * FROM "users" WHERE "state" = 'Round Top' LIMIT 100"#
        );
    }

    #[test]
    fn location_preserves_original_spacing() {
        let cols = vec!["city".into(), "score".into()];
        assert_eq!(
            nl_to_sql("users", "users from 'New  York'", &cols),
            r#"SELECT * FROM "users" WHERE "city" = 'New  York' LIMIT 100"#
        );
        assert_eq!(
            nl_to_sql("users", "users from São  Paulo top 2 by score", &cols),
            r#"SELECT * FROM "users" WHERE "city" = 'São  Paulo' ORDER BY "score" DESC LIMIT 2"#
        );
    }

    #[test]
    fn a_number_in_a_location_does_not_set_a_limit() {
        let cols = vec!["city".into(), "score".into()];
        assert_eq!(
            nl_to_sql("users", "users from Top 5 Ranch", &cols),
            r#"SELECT * FROM "users" WHERE "city" = 'Top 5 Ranch' LIMIT 100"#
        );
        assert_eq!(
            nl_to_sql("users", "top 2 by score from Top 5 Ranch", &cols),
            r#"SELECT * FROM "users" WHERE "city" = 'Top 5 Ranch' ORDER BY "score" DESC LIMIT 2"#
        );
    }

    #[test]
    fn location_and_comparison_both_filter_before_ranking() {
        let cols = vec!["state".into(), "score".into(), "team".into()];
        assert_eq!(
            nl_to_sql("users", "show users from California where score > 5", &cols),
            r#"SELECT * FROM "users" WHERE "state" = 'California' AND "score" > 5 LIMIT 100"#
        );
        assert_eq!(
            nl_to_sql(
                "users",
                "users from California limit 3 where team is red",
                &cols
            ),
            r#"SELECT * FROM "users" WHERE "state" = 'California' AND "team" = 'red' LIMIT 3"#
        );
        assert_eq!(
            nl_to_sql(
                "users",
                "users from California where team is red top 2 by score",
                &cols
            ),
            r#"SELECT * FROM "users" WHERE "state" = 'California' AND "team" = 'red' ORDER BY "score" DESC LIMIT 2"#
        );
        assert_eq!(
            nl_to_sql(
                "users",
                "count users from California where score > 5",
                &cols
            ),
            r#"SELECT COUNT(*) AS count FROM "users" WHERE "state" = 'California' AND "score" > 5"#
        );
    }

    #[test]
    fn quoted_location_keeps_clause_words_inside_the_literal() {
        let cols = vec!["location".into(), "score".into()];
        assert_eq!(
            nl_to_sql("users", "users from 'Place where roads meet'", &cols),
            r#"SELECT * FROM "users" WHERE "location" = 'Place where roads meet' LIMIT 100"#
        );
        assert_eq!(
            nl_to_sql(
                "users",
                r#"users from "Hill top 3 by Lake" where score > 5"#,
                &cols
            ),
            r#"SELECT * FROM "users" WHERE "location" = 'Hill top 3 by Lake' AND "score" > 5 LIMIT 100"#
        );
    }

    #[test]
    fn row_limit_suffixes_do_not_extend_a_location() {
        let cols = vec!["state".into(), "score".into()];
        assert_eq!(
            nl_to_sql("users", "users from California limit 2 rows", &cols),
            r#"SELECT * FROM "users" WHERE "state" = 'California' LIMIT 2"#
        );
        assert_eq!(
            nl_to_sql("users", "users from California top 1 row by score", &cols),
            r#"SELECT * FROM "users" WHERE "state" = 'California' ORDER BY "score" DESC LIMIT 1"#
        );
    }

    #[test]
    fn ranking_prefers_the_longest_known_column_before_a_filter() {
        let cols = vec!["total".into(), "Total Score".into(), "team".into()];
        assert_eq!(
            nl_to_sql("players", "top 2 by total score where team is red", &cols),
            r#"SELECT * FROM "players" WHERE "team" = 'red' ORDER BY "Total Score" DESC LIMIT 2"#
        );
        assert_eq!(
            nl_to_sql("players", "top 2 by total score?", &cols),
            r#"SELECT * FROM "players" ORDER BY "Total Score" DESC LIMIT 2"#
        );
        assert_eq!(
            nl_to_sql("players", "top 2 by unknown field", &cols),
            r#"SELECT * FROM "players" LIMIT 2"#
        );
    }

    #[test]
    fn unmatched_apostrophe_does_not_hide_the_ranking_clause() {
        let cols = vec!["city".into(), "score".into()];
        assert_eq!(
            nl_to_sql("users", "users from Rock 'n Roll top 2 by score", &cols),
            r#"SELECT * FROM "users" WHERE "city" = 'Rock ''n Roll' ORDER BY "score" DESC LIMIT 2"#
        );
        assert_eq!(
            nl_to_sql(
                "users",
                "users from Rock 'n Roll where team is 'red' top 2 by score",
                &["city".into(), "team".into(), "score".into()]
            ),
            r#"SELECT * FROM "users" WHERE "city" = 'Rock ''n Roll' AND "team" = 'red' ORDER BY "score" DESC LIMIT 2"#
        );
    }

    #[test]
    fn ranking_consumes_clause_words_in_a_known_column() {
        let cols = vec![
            "total".into(),
            "Total From Sales".into(),
            "state".into(),
            "Score Where Team Is Red".into(),
            "team".into(),
        ];
        assert_eq!(
            nl_to_sql("users", "top 2 by Total From Sales", &cols),
            r#"SELECT * FROM "users" ORDER BY "Total From Sales" DESC LIMIT 2"#
        );
        assert_eq!(
            nl_to_sql("users", "top 2 by Total From Sales from California", &cols),
            r#"SELECT * FROM "users" WHERE "state" = 'California' ORDER BY "Total From Sales" DESC LIMIT 2"#
        );
        assert_eq!(
            nl_to_sql("users", "top 2 by score where team is red", &cols),
            r#"SELECT * FROM "users" ORDER BY "Score Where Team Is Red" DESC LIMIT 2"#
        );
    }

    #[test]
    fn punctuated_limit_ends_the_ranking_field() {
        let cols = vec!["score limit".into(), "score".into()];
        for n in ["2", "2.", "2?", "2,"] {
            let question = format!("top 5 by score limit {n}");
            assert_eq!(
                nl_to_sql("users", &question, &cols),
                r#"SELECT * FROM "users" ORDER BY "score" DESC LIMIT 2"#
            );
        }
    }

    #[test]
    fn comparison_after_the_ranking_column_keeps_both_clauses() {
        let cols = vec!["score".into(), "Total From Sales".into(), "state".into()];
        assert_eq!(
            nl_to_sql("players", "top 2 by score > 5", &cols),
            r#"SELECT * FROM "players" WHERE "score" > 5 ORDER BY "score" DESC LIMIT 2"#
        );
        assert_eq!(
            nl_to_sql("players", "top 2 by total from sales above 5", &cols),
            r#"SELECT * FROM "players" WHERE "Total From Sales" > 5 ORDER BY "Total From Sales" DESC LIMIT 2"#
        );
    }

    #[test]
    fn balanced_phrases_keep_internal_apostrophes() {
        let cols = vec!["city".into(), "team".into(), "Rock 'n Roll".into()];
        assert_eq!(
            nl_to_sql(
                "users",
                "users from 'Place where Rock 'n Roll lives'",
                &cols
            ),
            r#"SELECT * FROM "users" WHERE "city" = 'Place where Rock ''n Roll lives' LIMIT 100"#
        );
        assert_eq!(
            nl_to_sql(
                "users",
                "top 2 by 'Rock 'n Roll' where team is 'Rock 'n Roll'",
                &cols
            ),
            r#"SELECT * FROM "users" WHERE "team" = 'Rock ''n Roll' ORDER BY "Rock 'n Roll" DESC LIMIT 2"#
        );
    }

    #[test]
    fn numeric_clause_can_be_part_of_a_known_column() {
        let cols = vec!["score".into(), "Score Limit 2".into()];
        assert_eq!(
            nl_to_sql("players", "top 5 by Score Limit 2", &cols),
            r#"SELECT * FROM "players" ORDER BY "Score Limit 2" DESC LIMIT 5"#
        );
        assert_eq!(
            nl_to_sql("players", "top 5 by Score Limit 3", &cols),
            r#"SELECT * FROM "players" ORDER BY "score" DESC LIMIT 3"#
        );
    }

    #[test]
    fn an_unknown_multiword_field_does_not_rank_by_a_known_prefix() {
        assert_eq!(
            nl_to_sql("players", "top 2 by score adjusted", &["score".into()]),
            r#"SELECT * FROM "players" LIMIT 2"#
        );
    }

    #[test]
    fn quoted_prefix_is_a_fallback_for_a_longer_literal_name() {
        let cols = vec!["Q1".into(), r#""Q1" Sales"#.into()];
        assert_eq!(
            nl_to_sql("players", r#"top 2 by "Q1" Sales"#, &cols),
            r#"SELECT * FROM "players" ORDER BY """Q1"" Sales" DESC LIMIT 2"#
        );
        assert_eq!(
            nl_to_sql("players", r#"top 2 by "Q1" Sales"#, &cols[..1]),
            r#"SELECT * FROM "players" ORDER BY "Q1" DESC LIMIT 2"#
        );
    }

    #[test]
    fn top_by_orders_filtered_results_using_known_column_names() {
        let cols = vec!["Score".into(), "team".into(), "state".into()];
        assert_eq!(
            nl_to_sql("players", "TOP 2 BY score where team is red", &cols),
            r#"SELECT * FROM "players" WHERE "team" = 'red' ORDER BY "Score" DESC LIMIT 2"#
        );
        assert_eq!(
            nl_to_sql("players", "top 3 by score from California", &cols),
            r#"SELECT * FROM "players" WHERE "state" = 'California' ORDER BY "Score" DESC LIMIT 3"#
        );
        assert_eq!(
            nl_to_sql("players", "top 2 by missing", &cols),
            r#"SELECT * FROM "players" LIMIT 2"#
        );
        assert_eq!(
            nl_to_sql("players", "limit 2", &cols),
            r#"SELECT * FROM "players" LIMIT 2"#
        );
        assert_eq!(
            nl_to_sql("players", "top 2 by a\"b?", &["a\"b".into()]),
            r#"SELECT * FROM "players" ORDER BY "a""b" DESC LIMIT 2"#
        );
        assert_eq!(
            nl_to_sql(
                "players",
                "top 2 by rating?",
                &["rating".into(), "rating?".into()]
            ),
            r#"SELECT * FROM "players" ORDER BY "rating?" DESC LIMIT 2"#
        );
    }
}
