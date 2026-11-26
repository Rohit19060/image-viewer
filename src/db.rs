//! SQLite-backed library index.
//!
//! A single worker thread owns the connection: `rusqlite::Connection` is not
//! `Sync`, and keeping it on one thread avoids lock contention during a large
//! upsert. The UI only sends commands and receives snapshots on open.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::mpsc::{Receiver, Sender, channel},
    thread,
};

use rusqlite::{Connection, params};

#[derive(Clone, Debug)]
pub struct MediaRecord {
    pub path: String,
    pub size: i64,
    pub modified: i64,
    pub kind: &'static str,
    pub date_taken: i64,
    pub date_source: &'static str,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub description: Option<String>,
}

/// Previously indexed values for a file. A matching `(size, modified)` pair
/// lets the metadata worker skip EXIF reads entirely on Refresh.
#[derive(Clone, Debug)]
pub struct CachedMetadata {
    pub size: i64,
    pub modified: i64,
    pub date_taken: i64,
    pub date_source: String,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub description: Option<String>,
}

#[derive(Clone, Debug)]
pub struct MetadataUpdate {
    pub path: String,
    pub date_taken: i64,
    pub date_source: String,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub description: Option<String>,
}

#[derive(Debug)]
pub enum DbCommand {
    /// Open (or create) the library and return cached metadata before a scan.
    LoadMetadata { root: PathBuf },
    /// Replace the media table with the freshly walked entries and load tags.
    Open {
        root: PathBuf,
        records: Vec<MediaRecord>,
    },
    /// Persist a batch of freshly read EXIF values.
    UpdateMetadata { updates: Vec<MetadataUpdate> },
    SetAssignment {
        path: String,
        dimension: String,
        value: Option<String>,
    },
}

#[derive(Debug)]
pub enum DbEvent {
    MetadataLoaded { entries: Vec<(PathBuf, CachedMetadata)> },
    Loaded {
        assignments: Vec<(String, String, String)>,
    },
    Failed(String),
}

pub fn database_path(root: &Path) -> PathBuf {
    root.join(".image-viewer").join("library.db")
}

pub fn spawn_db_worker(result_tx: Sender<DbEvent>) -> Sender<DbCommand> {
    let (command_tx, command_rx) = channel();
    thread::spawn(move || run(command_rx, &result_tx));
    command_tx
}

fn run(command_rx: Receiver<DbCommand>, result_tx: &Sender<DbEvent>) {
    let mut connection: Option<Connection> = None;
    while let Ok(command) = command_rx.recv() {
        match command {
            DbCommand::LoadMetadata { root } => {
                let opened = match connection.take() {
                    Some(connection) => connection,
                    None => match ensure_schema(&root) {
                        Ok(connection) => connection,
                        Err(error) => {
                            let _ = result_tx.send(DbEvent::Failed(error.to_string()));
                            continue;
                        }
                    },
                };
                match load_metadata(&opened) {
                    Ok(entries) => {
                        connection = Some(opened);
                        let _ = result_tx.send(DbEvent::MetadataLoaded { entries });
                    }
                    Err(error) => {
                        let _ = result_tx.send(DbEvent::Failed(error.to_string()));
                    }
                }
            }
            DbCommand::Open { root, records } => {
                // Drop the read-only connection before reopening with WAL writes.
                connection = None;
                match open(&root, &records) {
                    Ok(opened) => match load_assignments(&opened) {
                        Ok(assignments) => {
                            connection = Some(opened);
                            let _ = result_tx.send(DbEvent::Loaded { assignments });
                        }
                        Err(error) => {
                            let _ = result_tx.send(DbEvent::Failed(error.to_string()));
                        }
                    },
                    Err(error) => {
                        let _ = result_tx.send(DbEvent::Failed(error.to_string()));
                    }
                }
            }
            DbCommand::UpdateMetadata { updates } => {
                if let Some(connection) = &mut connection {
                    if let Err(error) = update_metadata(connection, &updates) {
                        let _ = result_tx.send(DbEvent::Failed(error.to_string()));
                    }
                }
            }
            DbCommand::SetAssignment {
                path,
                dimension,
                value,
            } => {
                if let Some(connection) = &connection {
                    let result = match value {
                        Some(value) => connection.execute(
                            "INSERT INTO assignments (path, dimension, value) VALUES (?1, ?2, ?3)
                             ON CONFLICT(path, dimension) DO UPDATE SET value = excluded.value",
                            params![path, dimension, value],
                        ),
                        None => connection.execute(
                            "DELETE FROM assignments WHERE path = ?1 AND dimension = ?2",
                            params![path, dimension],
                        ),
                    };
                    if let Err(error) = result {
                        let _ = result_tx.send(DbEvent::Failed(error.to_string()));
                    }
                }
            }
        }
    }
}

fn load_assignments(
    connection: &Connection,
) -> Result<Vec<(String, String, String)>, rusqlite::Error> {
    let mut statement = connection.prepare("SELECT path, dimension, value FROM assignments")?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    rows.collect()
}

fn load_metadata(
    connection: &Connection,
) -> Result<Vec<(PathBuf, CachedMetadata)>, rusqlite::Error> {
    let mut statement = connection.prepare(
        "SELECT path, size, modified, date_taken, date_source, lat, lon, description FROM media",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            PathBuf::from(row.get::<_, String>(0)?),
            CachedMetadata {
                size: row.get(1)?,
                modified: row.get(2)?,
                date_taken: row.get(3)?,
                date_source: row.get(4)?,
                lat: row.get(5)?,
                lon: row.get(6)?,
                description: row.get(7)?,
            },
        ))
    })?;
    rows.collect()
}

fn ensure_schema(root: &Path) -> Result<Connection, rusqlite::Error> {
    let path = database_path(root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
                Some(error.to_string()),
            )
        })?;
    }
    let connection = Connection::open(path)?;
    connection.busy_timeout(std::time::Duration::from_secs(5))?;
    connection.execute_batch(
        "PRAGMA journal_mode = WAL;
         CREATE TABLE IF NOT EXISTS media (
             path TEXT PRIMARY KEY,
             size INTEGER NOT NULL,
             modified INTEGER NOT NULL,
             kind TEXT NOT NULL,
             date_taken INTEGER NOT NULL,
             date_source TEXT NOT NULL,
             lat REAL,
             lon REAL,
             description TEXT
         );
         CREATE TABLE IF NOT EXISTS assignments (
             path TEXT NOT NULL,
             dimension TEXT NOT NULL,
             value TEXT NOT NULL,
             PRIMARY KEY (path, dimension)
         );",
    )?;
    Ok(connection)
}

fn open(root: &Path, records: &[MediaRecord]) -> Result<Connection, rusqlite::Error> {
    let mut connection = ensure_schema(root)?;
    let transaction = connection.transaction()?;
    {
        let mut delete = transaction.prepare("DELETE FROM media")?;
        delete.execute([])?;
        let mut insert = transaction.prepare(
            "INSERT INTO media
             (path, size, modified, kind, date_taken, date_source, lat, lon, description)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        for record in records {
            insert.execute(params![
                record.path,
                record.size,
                record.modified,
                record.kind,
                record.date_taken,
                record.date_source,
                record.lat,
                record.lon,
                record.description,
            ])?;
        }
    }
    transaction.commit()?;
    Ok(connection)
}

fn update_metadata(
    connection: &mut Connection,
    updates: &[MetadataUpdate],
) -> Result<(), rusqlite::Error> {
    if updates.is_empty() {
        return Ok(());
    }
    let transaction = connection.transaction()?;
    {
        let mut statement = transaction.prepare(
            "UPDATE media SET date_taken = ?2, date_source = ?3, lat = ?4, lon = ?5,
             description = ?6 WHERE path = ?1",
        )?;
        for update in updates {
            statement.execute(params![
                update.path,
                update.date_taken,
                update.date_source,
                update.lat,
                update.lon,
                update.description,
            ])?;
        }
    }
    transaction.commit()
}
