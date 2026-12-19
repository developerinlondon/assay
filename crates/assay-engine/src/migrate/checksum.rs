//! Content parity between the two stores. A row count cannot see a
//! value coerced wrongly, so every cell is hashed as bound for the insert
//! and again as read back from Postgres. Row hashes are summed, so the
//! digest ignores row order, which differs between the two backends.

use anyhow::{Context, Result, anyhow};
use futures_util::TryStreamExt;
use sha2::{Digest as _, Sha256};
use sqlx::Row;
use sqlx::postgres::PgRow;

use super::schema::{Column, Table, quoted};
use super::value::Bound;

/// Order-independent digest over a table's rows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TableDigest(u128);

impl TableDigest {
    pub fn add_row(&mut self, cells: &[Bound], columns: &[Column]) {
        let mut hasher = Sha256::new();
        for (cell, column) in cells.iter().zip(columns) {
            encode(&mut hasher, cell, &column.udt);
        }
        let hash = hasher.finalize();
        let mut head = [0u8; 16];
        head.copy_from_slice(&hash[..16]);
        self.0 = self.0.wrapping_add(u128::from_be_bytes(head));
    }
}

impl std::fmt::Display for TableDigest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:032x}", self.0)
    }
}

/// Digest of `columns` of `table` as Postgres now holds them, streamed
/// so a large table is never held in memory.
pub async fn target_digest(
    target: &sqlx::PgPool,
    table: &Table,
    columns: &[Column],
) -> Result<TableDigest> {
    let select = columns
        .iter()
        .map(|c| format!(r#""{}"::{}"#, c.name, read_cast(&c.udt)))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!("SELECT {select} FROM {}", quoted(table));
    let mut rows = sqlx::query(&sql).fetch(target);
    let mut digest = TableDigest::default();
    while let Some(row) = rows
        .try_next()
        .await
        .with_context(|| format!("read back {table}"))?
    {
        let cells = columns
            .iter()
            .enumerate()
            .map(|(idx, c)| read_target(&row, idx, &c.udt))
            .collect::<Result<Vec<_>>>()
            .with_context(|| format!("decode a row of {table}"))?;
        digest.add_row(&cells, columns);
    }
    Ok(digest)
}

/// The cast that makes Postgres return a column in the shape
/// [`super::value::coerce`] produces for it.
fn read_cast(udt: &str) -> &'static str {
    match udt {
        "bool" => "bool",
        "int2" | "int4" | "int8" => "int8",
        "float4" | "float8" | "numeric" => "float8",
        "bytea" => "bytea",
        "_text" | "_varchar" => "text[]",
        _ => "text",
    }
}

fn read_target(row: &PgRow, idx: usize, udt: &str) -> Result<Bound> {
    Ok(match read_cast(udt) {
        "bool" => Bound::Bool(row.try_get(idx)?),
        "int8" => Bound::I64(row.try_get(idx)?),
        "float8" => Bound::F64(row.try_get(idx)?),
        "bytea" => Bound::Bytes(row.try_get(idx)?),
        "text[]" => Bound::TextArray(row.try_get(idx)?),
        _ => Bound::Text(row.try_get(idx)?),
    })
}

/// Tagged and length-prefixed so adjacent cells cannot run together.
/// Integers of either width encode alike (read back as `int8`), `float4`
/// is narrowed on both sides, and JSON compares by meaning because
/// `jsonb` re-orders keys and re-spaces the text.
fn encode(hasher: &mut Sha256, cell: &Bound, udt: &str) {
    let (tag, bytes): (u8, Option<Vec<u8>>) = match cell {
        Bound::Text(v) => (1, v.as_deref().map(|s| text_bytes(s, udt))),
        Bound::Bool(v) => (2, v.map(|b| vec![u8::from(b)])),
        Bound::I32(v) => (3, v.map(|i| i64::from(i).to_be_bytes().to_vec())),
        Bound::I64(v) => (3, v.map(|i| i.to_be_bytes().to_vec())),
        Bound::F64(v) => (4, v.map(|f| float_bytes(f, udt))),
        Bound::Bytes(v) => (5, v.clone()),
        Bound::TextArray(v) => (6, v.as_ref().map(|a| a.join("\u{1f}").into_bytes())),
    };
    hasher.update([tag]);
    match bytes {
        None => hasher.update([0u8]),
        Some(bytes) => {
            hasher.update([1u8]);
            hasher.update((bytes.len() as u64).to_be_bytes());
            hasher.update(&bytes);
        }
    }
}

fn text_bytes(value: &str, udt: &str) -> Vec<u8> {
    if matches!(udt, "json" | "jsonb")
        && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(value)
    {
        return canonical_json(&parsed).into_bytes();
    }
    value.as_bytes().to_vec()
}

fn float_bytes(value: f64, udt: &str) -> Vec<u8> {
    if udt == "float4" {
        (value as f32).to_bits().to_be_bytes().to_vec()
    } else {
        value.to_bits().to_be_bytes().to_vec()
    }
}

/// JSON text with object keys sorted, whatever map ordering serde_json
/// was built with.
fn canonical_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let fields = keys
                .into_iter()
                .map(|k| {
                    format!(
                        "{}:{}",
                        serde_json::Value::from(k.as_str()),
                        canonical_json(&map[k])
                    )
                })
                .collect::<Vec<_>>();
            format!("{{{}}}", fields.join(","))
        }
        serde_json::Value::Array(items) => {
            let items = items.iter().map(canonical_json).collect::<Vec<_>>();
            format!("[{}]", items.join(","))
        }
        scalar => scalar.to_string(),
    }
}

/// The error a mismatch reports. Kept here so the wording sits next to
/// what the digest does and does not compare.
pub fn mismatch(table: &Table, source: TableDigest, target: TableDigest) -> anyhow::Error {
    anyhow!(
        "{table}: content checksum differs after the copy (source {source}, target {target}) — \
         a value changed on the way across"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(udt: &str) -> Column {
        Column {
            name: "c".to_string(),
            udt: udt.to_string(),
        }
    }

    fn digest(rows: &[Vec<Bound>], columns: &[Column]) -> TableDigest {
        let mut d = TableDigest::default();
        for row in rows {
            d.add_row(row, columns);
        }
        d
    }

    #[test]
    fn row_order_does_not_change_the_digest() {
        let cols = [column("text")];
        let a = vec![Bound::Text(Some("a".into()))];
        let b = vec![Bound::Text(Some("b".into()))];
        assert_eq!(
            digest(&[a.clone(), b.clone()], &cols),
            digest(&[b, a], &cols)
        );
    }

    #[test]
    fn a_changed_value_changes_the_digest() {
        let cols = [column("float8")];
        let before = digest(&[vec![Bound::F64(Some(1.5))]], &cols);
        let after = digest(&[vec![Bound::F64(Some(1.5000001))]], &cols);
        assert_ne!(before, after);
    }

    #[test]
    fn null_and_empty_text_are_different_values() {
        let cols = [column("text")];
        assert_ne!(
            digest(&[vec![Bound::Text(None)]], &cols),
            digest(&[vec![Bound::Text(Some(String::new()))]], &cols)
        );
    }

    #[test]
    fn cells_cannot_shift_across_a_column_boundary() {
        let cols = [column("text"), column("text")];
        let left = vec![
            Bound::Text(Some("ab".into())),
            Bound::Text(Some("c".into())),
        ];
        let right = vec![
            Bound::Text(Some("a".into())),
            Bound::Text(Some("bc".into())),
        ];
        assert_ne!(digest(&[left], &cols), digest(&[right], &cols));
    }

    #[test]
    fn an_int4_bound_matches_its_int8_read_back() {
        let cols = [column("int4")];
        assert_eq!(
            digest(&[vec![Bound::I32(Some(7))]], &cols),
            digest(&[vec![Bound::I64(Some(7))]], &cols)
        );
    }

    #[test]
    fn jsonb_reformatting_is_not_a_difference() {
        let cols = [column("jsonb")];
        let written = vec![Bound::Text(Some(r#"{"b":1,"a":[true,null]}"#.into()))];
        let stored = vec![Bound::Text(Some(r#"{"a": [true, null], "b": 1}"#.into()))];
        assert_eq!(digest(&[written], &cols), digest(&[stored], &cols));
    }

    #[test]
    fn jsonb_with_a_changed_value_is_a_difference() {
        let cols = [column("jsonb")];
        let written = vec![Bound::Text(Some(r#"{"a":1}"#.into()))];
        let stored = vec![Bound::Text(Some(r#"{"a": 2}"#.into()))];
        assert_ne!(digest(&[written], &cols), digest(&[stored], &cols));
    }
}
