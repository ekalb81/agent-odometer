use crate::model::TokenTotals;
use crate::paths::{normalized_path_key, strip_verbatim_prefix};
use rusqlite::{Connection, OpenFlags};
use std::collections::HashMap;
use std::path::Path;

#[derive(Clone)]
pub(super) struct Generation {
    pub row: i64,
    pub model: Option<String>,
    pub tokens: TokenTotals,
}

pub(super) enum ReadGenerationsError {
    /// Security/layout violation (e.g. symlink escaping `conversations/`). Must fail closed.
    InvalidLayout(anyhow::Error),
    /// Transient or unsupported DB state (locked, missing `-shm`, schema version mismatch, corrupt).
    Unavailable(anyhow::Error),
}

pub(super) fn read_generations(
    root: &Path,
    id: &str,
) -> Result<HashMap<u64, Generation>, ReadGenerationsError> {
    let directory = root.join("conversations");
    let database = directory.join(format!("{id}.db"));
    let metadata = match database.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(error) => return Err(ReadGenerationsError::Unavailable(error.into())),
    };
    let dir_ok = directory
        .symlink_metadata()
        .map_err(|e| ReadGenerationsError::Unavailable(e.into()))?
        .is_dir();
    if !metadata.is_file() || !dir_ok {
        return Err(ReadGenerationsError::InvalidLayout(anyhow::anyhow!(
            "Antigravity database is outside its expected layout"
        )));
    }
    let database = database
        .canonicalize()
        .map_err(|e| ReadGenerationsError::Unavailable(e.into()))?;
    let expected_dir = root
        .canonicalize()
        .map_err(|e| ReadGenerationsError::Unavailable(e.into()))?
        .join("conversations");
    let parent_ok = database.parent().is_some_and(|parent| {
        normalized_path_key(parent, true) == normalized_path_key(&expected_dir, true)
    });
    if !parent_ok {
        return Err(ReadGenerationsError::InvalidLayout(anyhow::anyhow!(
            "Antigravity database is outside its expected directory"
        )));
    }

    let wal = expected_dir.join(format!("{id}.db-wal"));
    let uri_path = strip_verbatim_prefix(&database);
    let mut uri = tauri::Url::from_file_path(uri_path).map_err(|()| {
        ReadGenerationsError::InvalidLayout(anyhow::anyhow!("invalid Antigravity database path"))
    })?;
    let has_nonempty_wal = match wal.symlink_metadata() {
        Ok(meta) if meta.is_file() => meta.len() > 32,
        Ok(_) => {
            return Err(ReadGenerationsError::InvalidLayout(anyhow::anyhow!(
                "invalid Antigravity WAL file"
            )))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(ReadGenerationsError::Unavailable(error.into())),
    };

    // Always prefer standard `mode=ro` with SQLite locking so we never read torn
    // pages from a live Antigravity write connection. Only fall back to
    // `immutable=1` on a non-WAL database when a read-only backup mount refuses
    // sidecar creation.
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    uri.set_query(Some("mode=ro"));
    let connection = match Connection::open_with_flags(uri.as_str(), flags) {
        Ok(conn) => conn,
        Err(first_err) if !has_nonempty_wal => {
            uri.set_query(Some("mode=ro&immutable=1"));
            Connection::open_with_flags(uri.as_str(), flags)
                .map_err(|_| ReadGenerationsError::Unavailable(first_err.into()))?
        }
        Err(err) => return Err(ReadGenerationsError::Unavailable(err.into())),
    };
    connection
        .busy_timeout(std::time::Duration::from_millis(150))
        .map_err(|e| ReadGenerationsError::Unavailable(e.into()))?;
    connection
        .pragma_update(None, "query_only", true)
        .map_err(|e| ReadGenerationsError::Unavailable(e.into()))?;
    connection
        .pragma_update(None, "trusted_schema", false)
        .map_err(|e| ReadGenerationsError::Unavailable(e.into()))?;
    let version: u32 = connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|e| ReadGenerationsError::Unavailable(e.into()))?;
    if version != 1 {
        return Err(ReadGenerationsError::Unavailable(anyhow::anyhow!(
            "unsupported Antigravity conversation database version ({version})"
        )));
    }
    let mut query = connection
        .prepare("SELECT idx, data FROM gen_metadata WHERE typeof(data) = 'blob' AND length(data) <= 1048576 ORDER BY idx")
        .map_err(|e| ReadGenerationsError::Unavailable(e.into()))?;
    let mut rows = query
        .query([])
        .map_err(|e| ReadGenerationsError::Unavailable(e.into()))?;
    let mut generations = HashMap::<u64, Option<Generation>>::new();
    while let Some(row) = rows
        .next()
        .map_err(|e| ReadGenerationsError::Unavailable(e.into()))?
    {
        let Ok(rusqlite::types::ValueRef::Blob(bytes)) = row.get_ref(1) else {
            continue;
        };
        let Ok(idx) = row.get(0) else {
            continue;
        };
        let Some((mut steps, generation)) = decode_generation(idx, bytes) else {
            continue;
        };
        steps.sort_unstable();
        steps.dedup();
        for step in steps {
            generations
                .entry(step)
                .and_modify(|entry| *entry = None)
                .or_insert_with(|| Some(generation.clone()));
        }
    }
    Ok(generations
        .into_iter()
        .filter_map(|(step, generation)| Some((step, generation?)))
        .collect())
}

// Only the fields needed from gen_metadata v1. Unknown fields are skipped.
// The generation links its ChatModel message to transcript step indices.
fn decode_generation(row: i64, mut bytes: &[u8]) -> Option<(Vec<u64>, Generation)> {
    let mut steps = Vec::new();
    let mut generation = None;
    while !bytes.is_empty() {
        match field(&mut bytes)? {
            (1, Field::Bytes(chat_model)) => generation = decode_chat_model(row, chat_model),
            (2, Field::Number(step)) => steps.push(step),
            (2, Field::Bytes(mut packed)) => {
                while !packed.is_empty() {
                    steps.push(varint(&mut packed)?);
                }
            }
            _ => {}
        }
    }
    Some((steps, generation?))
}

fn decode_chat_model(row: i64, mut bytes: &[u8]) -> Option<Generation> {
    let mut tokens = None;
    let mut model = None;
    let mut display_name = None;
    while !bytes.is_empty() {
        match field(&mut bytes)? {
            (4, Field::Bytes(usage)) => tokens = decode_usage(usage),
            (19, Field::Bytes(config)) => model = model_text(config),
            (21, Field::Bytes(name)) => display_name = model_text(name),
            _ => {}
        }
    }
    Some(Generation {
        row,
        model: model.or(display_name),
        tokens: tokens?,
    })
}

fn model_text(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?.trim();
    (!text.is_empty() && text.len() <= 128 && !text.chars().any(char::is_control))
        .then(|| text.to_owned())
}

fn decode_usage(mut bytes: &[u8]) -> Option<TokenTotals> {
    let mut input = 0u64;
    let mut output = None;
    let mut cache_write = 0;
    let mut cache_read = 0;
    let mut thinking = 0;
    let mut response = 0;
    while !bytes.is_empty() {
        match field(&mut bytes)? {
            (2, Field::Number(n)) => input = n,
            (3, Field::Number(n)) => output = Some(n),
            (4, Field::Number(n)) => cache_write = n,
            (5, Field::Number(n)) => cache_read = n,
            (9, Field::Number(n)) => thinking = n,
            (10, Field::Number(n)) => response = n,
            _ => {}
        }
    }
    let input_tokens = input.checked_add(cache_read)?.checked_add(cache_write)?;
    let output_tokens = match output {
        Some(n) => n,
        None => thinking.checked_add(response)?,
    };
    let total_tokens = input_tokens.checked_add(output_tokens)?;
    (total_tokens > 0).then_some(TokenTotals {
        input_tokens,
        cached_input_tokens: cache_read,
        cache_creation_input_tokens: cache_write,
        output_tokens,
        reasoning_output_tokens: thinking.min(output_tokens),
        total_tokens,
        ..Default::default()
    })
}

enum Field<'a> {
    Number(u64),
    Bytes(&'a [u8]),
    Skipped,
}

fn field<'a>(bytes: &mut &'a [u8]) -> Option<(u64, Field<'a>)> {
    let tag = varint(bytes)?;
    let value = match tag & 7 {
        0 => Field::Number(varint(bytes)?),
        1 => {
            take(bytes, 8)?;
            Field::Skipped
        }
        2 => {
            let len = usize::try_from(varint(bytes)?).ok()?;
            Field::Bytes(take(bytes, len)?)
        }
        5 => {
            take(bytes, 4)?;
            Field::Skipped
        }
        _ => return None,
    };
    (tag >> 3 != 0).then_some((tag >> 3, value))
}

fn take<'a>(bytes: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    let (head, tail) = bytes.split_at_checked(n)?;
    *bytes = tail;
    Some(head)
}

fn varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut result = 0;
    for shift in (0..64).step_by(7) {
        let byte = take(bytes, 1)?[0];
        if shift == 63 && byte > 1 {
            return None;
        }
        result |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(result);
        }
    }
    None
}
