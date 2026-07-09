/*
 * DICOM Gateway: A DICOM gateway translating DIMSE <-> DICOMWeb
 * Copyright (C) 2026 IHE-RO Tooling Group
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as published by
 * the Free Software Foundation, version 3.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY. See the GNU Affero General Public License
 * for more details (https://www.gnu.org/licenses/).
 */
//! A small blocking SQLite connection pool.
//!
//! WAL mode lets many readers run concurrently; writers still serialize at the
//! SQLite level. Connections are lent out as [`PooledConn`] guards that return
//! themselves to the pool on drop; when all connections are busy the caller
//! blocks on a condvar until one is freed.

use anyhow::{anyhow, Context, Result};
use rusqlite::Connection;
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Condvar, Mutex},
};

/// Maximum number of SQLite connections kept open simultaneously.
/// SQLite WAL mode allows this many concurrent readers; writers still
/// serialize at the SQLite level, but readers no longer block each other.
const POOL_SIZE: usize = 8;

struct PoolInner {
    idle:     VecDeque<Connection>,
    in_use:   usize,
    max_size: usize,
    db_path:  PathBuf,
}

pub(super) struct ConnectionPool {
    inner: Mutex<PoolInner>,
    cond:  Condvar,
}

impl ConnectionPool {
    pub(super) fn new(first_conn: Connection, db_path: PathBuf) -> Self {
        let mut idle = VecDeque::with_capacity(POOL_SIZE);
        idle.push_back(first_conn);
        Self {
            inner: Mutex::new(PoolInner { idle, in_use: 0, max_size: POOL_SIZE, db_path }),
            cond: Condvar::new(),
        }
    }

    pub(super) fn get(&self) -> Result<PooledConn<'_>> {
        let mut inner = self.inner.lock().map_err(|_| anyhow!("pool mutex poisoned"))?;
        loop {
            if let Some(conn) = inner.idle.pop_front() {
                inner.in_use += 1;
                return Ok(PooledConn { conn: Some(conn), pool: self });
            }
            if inner.in_use < inner.max_size {
                let conn = open_db_connection(&inner.db_path)?;
                inner.in_use += 1;
                return Ok(PooledConn { conn: Some(conn), pool: self });
            }
            inner = self.cond.wait(inner).map_err(|_| anyhow!("pool condvar poisoned"))?;
        }
    }

    fn return_conn(&self, conn: Connection) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.idle.push_back(conn);
            inner.in_use = inner.in_use.saturating_sub(1);
        }
        self.cond.notify_one();
    }
}

pub(super) struct PooledConn<'a> {
    conn: Option<Connection>,
    pool: &'a ConnectionPool,
}

impl std::ops::Deref for PooledConn<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.conn.as_ref().unwrap()
    }
}

impl Drop for PooledConn<'_> {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            self.pool.return_conn(conn);
        }
    }
}

pub(super) fn open_db_connection(path: &PathBuf) -> Result<Connection> {
    let conn = Connection::open(path)
        .with_context(|| format!("Cannot open archive DB: {}", path.display()))?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")
        .context("Failed to configure SQLite pragmas")?;
    Ok(conn)
}
