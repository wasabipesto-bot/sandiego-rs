//! Groups for labels, such as artist to genre, from a CSV with the columns label, group and weight.
use crate::{finish, sha256};
use anyhow::{Context, Result, ensure};
use sqlx::PgPool;
use std::path::Path;

/// One CSV line; quotes may wrap a field, and a doubled quote inside one is a quote.
fn fields(line: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                out.last_mut().expect("never empty").push('"');
            }
            '"' => quoted = !quoted,
            ',' if !quoted => out.push(String::new()),
            c => out.last_mut().expect("never empty").push(c),
        }
    }
    out
}

pub async fn import(pool: &PgPool, file: &Path, kind: &str, apply: bool) -> Result<String> {
    let text = std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    let (mut labels, mut groups, mut weights) = (Vec::new(), Vec::new(), Vec::new());
    for (n, line) in text.lines().enumerate().skip(1).filter(|(_, l)| !l.trim().is_empty()) {
        let f = fields(line);
        ensure!(f.len() == 3, "line {}: expected label, group and weight", n + 1);
        labels.push(f[0].clone());
        groups.push(f[1].clone());
        weights.push(f[2].parse::<f32>().with_context(|| format!("line {}: unreadable weight", n + 1))?);
    }
    let mut tx = pool.begin().await?;
    // A label in the file gets exactly the groups in the file.
    sqlx::query("DELETE FROM label_group WHERE kind = $1 AND label = ANY($2)")
        .bind(kind)
        .bind(&labels)
        .execute(&mut *tx)
        .await?;
    let done = sqlx::query(
        "INSERT INTO label_group (kind, label, group_name, weight)
         SELECT $1, * FROM unnest($2::text[], $3::text[], $4::real[]) ON CONFLICT DO NOTHING",
    )
    .bind(kind)
    .bind(&labels)
    .bind(&groups)
    .bind(&weights)
    .execute(&mut *tx)
    .await?;
    let mut report = format!("{kind}: {} groups saved\n", done.rows_affected());
    finish(tx, "labels", &sha256(text.as_bytes()), &mut report, apply).await?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    #[test]
    fn quoted_fields() {
        assert_eq!(super::fields(r#""Earth, Wind & Fire",funk,0.5"#), ["Earth, Wind & Fire", "funk", "0.5"]);
        assert_eq!(super::fields(r#""The ""B"" Band",pop,1"#), [r#"The "B" Band"#, "pop", "1"]);
    }
}
