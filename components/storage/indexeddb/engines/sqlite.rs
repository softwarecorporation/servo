/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};

use log::{info, warn};
use malloc_size_of::{MallocSizeOf, MallocSizeOfOps};
use rusqlite::{Connection, Error, OptionalExtension, params};
use rustc_hash::FxHashMap;
use sea_query::{Condition, Expr, ExprTrait, IntoCondition, SqliteQueryBuilder};
use sea_query_rusqlite::RusqliteBinder;
use servo_base::threadpool::ThreadPool;
use storage_traits::indexeddb::{
    AsyncOperation, AsyncReadOnlyOperation, AsyncReadWriteOperation, BackendError,
    CreateObjectResult, IndexKey, IndexUpdate, IndexedDBIndex, IndexedDBKeyRange, IndexedDBKeyType,
    IndexedDBObjectStore, IndexedDBRecord, IndexedDBTxnMode, KeyPath, MAX_GENERATED_KEY,
    PutItemResult,
};

use crate::indexeddb::IndexedDBDescription;
use crate::indexeddb::engines::{KvsEngine, KvsTransaction};
use crate::shared::{DB_INIT_PRAGMAS, DB_PRAGMAS};

mod create;
mod database_model;
mod encoding;
mod object_data_model;
mod object_store_index_model;
mod object_store_model;

fn range_to_query(range: IndexedDBKeyRange) -> Condition {
    // Special case for optimization
    if let Some(singleton) = range.as_singleton() {
        let encoded = encoding::serialize(singleton);
        return Expr::column(object_data_model::Column::Key)
            .eq(encoded)
            .into_condition();
    }
    let mut parts = vec![];
    if let Some(upper) = range.upper.as_ref() {
        let upper_bytes = encoding::serialize(upper);
        let query = if range.upper_open {
            Expr::column(object_data_model::Column::Key).lt(upper_bytes)
        } else {
            Expr::column(object_data_model::Column::Key).lte(upper_bytes)
        };
        parts.push(query);
    }
    if let Some(lower) = range.lower.as_ref() {
        let lower_bytes = encoding::serialize(lower);
        let query = if range.lower_open {
            Expr::column(object_data_model::Column::Key).gt(lower_bytes)
        } else {
            Expr::column(object_data_model::Column::Key).gte(lower_bytes)
        };
        parts.push(query);
    }
    let mut condition = Condition::all();
    for part in parts {
        condition = condition.add(part);
    }
    condition
}

struct Session {
    connection: Connection,
    last_store: Option<object_store_model::Model>,
}

pub struct SqliteEngine {
    db_path: PathBuf,
    connection: Connection,
    // The manager owns the metadata connection throughout an upgrade.
    upgrade: Option<u64>,
    // The worker returns its connection before signaling batch completion.
    // No pool thread waits for JavaScript to issue the next request.
    sessions: FxHashMap<u64, mpsc::Receiver<Result<Session, Error>>>,
    read_pool: Arc<ThreadPool>,
    write_pool: Arc<ThreadPool>,
    created_db_path: bool,
}

impl SqliteEngine {
    fn object_store_by_name(
        connection: &Connection,
        store_name: &str,
    ) -> Result<object_store_model::Model, Error> {
        connection
            .prepare_cached("SELECT * FROM object_store WHERE name = ?")?
            .query_row(params![store_name], |row| {
                object_store_model::Model::try_from(row)
            })
    }

    // TODO: intake dual pools
    pub fn new(
        path: PathBuf,
        created: bool,
        db_info: &IndexedDBDescription,
        pool: Arc<ThreadPool>,
    ) -> Result<Self, Error> {
        let db_path = path.join("indexeddb.sqlite");
        let connection = Self::init_db(&db_path, db_info)?;

        for stmt in DB_PRAGMAS {
            // TODO: Handle errors properly
            let _ = connection.execute(stmt, ());
        }

        Ok(Self {
            connection,
            db_path,
            upgrade: None,
            sessions: FxHashMap::default(),
            read_pool: pool.clone(),
            write_pool: pool,
            created_db_path: created,
        })
    }

    /// Returns whether the physical db was created as part of `new`.
    pub(crate) fn created_db_path(&self) -> bool {
        self.created_db_path
    }

    fn init_db(path: &Path, db_info: &IndexedDBDescription) -> Result<Connection, Error> {
        let connection = Connection::open(path)?;
        if connection.table_exists(None, "database")? {
            create::install_index_cleanup(&connection)?;
            return Ok(connection);
        }
        info!("Initializing indexeddb database at {:?}", path);
        for stmt in DB_INIT_PRAGMAS {
            // FIXME(arihant2math): this fails occasionally
            let _ = connection.execute(stmt, ());
        }
        create::create_tables(&connection)?;
        // From https://w3c.github.io/IndexedDB/#database-version:
        // "When a database is first created, its version is 0 (zero)."
        connection.execute(
            "INSERT INTO database (name, origin, version) VALUES (?, ?, ?)",
            params![
                db_info.name.to_owned(),
                db_info.origin.to_owned().ascii_serialization(),
                i64::from_ne_bytes(0_u64.to_ne_bytes())
            ],
        )?;
        Ok(connection)
    }

    fn read_query(
        store_id: i32,
        key_range: IndexedDBKeyRange,
        count: Option<u32>,
        reverse: bool,
    ) -> sea_query::SelectStatement {
        use object_data_model::Column;
        use sea_query::Order;

        let mut query = sea_query::Query::select();
        query
            .from(Column::Table)
            .and_where(range_to_query(key_range).and(Expr::col(Column::ObjectStoreId).is(store_id)))
            .order_by(Column::Key, if reverse { Order::Desc } else { Order::Asc });
        // IndexedDB treats an omitted count and a count of zero as unlimited.
        if let Some(count) = count.filter(|count| *count != 0) {
            query.limit(u64::from(count));
        }
        query
    }

    fn get(
        connection: &Connection,
        store: &object_store_model::Model,
        key_range: IndexedDBKeyRange,
        column: object_data_model::Column,
    ) -> Result<Option<Vec<u8>>, Error> {
        use object_data_model::Column;

        // The composite primary key already guarantees one row. Binding a LIMIT
        // here makes SQLite recompile the cached statement on each lookup.
        if let Some(key) = key_range.as_singleton() {
            let sql = match column {
                Column::Key => "SELECT key FROM object_data WHERE object_store_id = ? AND key = ?",
                Column::Data => "SELECT data FROM object_data WHERE object_store_id = ? AND key = ?",
                _ => return Err(Error::InvalidQuery),
            };
            return connection
                .prepare_cached(sql)?
                .query_one(params![store.id, encoding::serialize(key)], |row| row.get(0))
                .optional();
        }

        // query_row stops at the first primary-key match without a bound LIMIT.
        let (sql, values) = Self::read_query(store.id, key_range, None, false)
            .column(column)
            .build_rusqlite(SqliteQueryBuilder);
        connection
            .prepare_cached(&sql)?
            .query_row(&*values.as_params(), |row| row.get(0))
            .optional()
    }

    fn get_key(
        connection: &Connection,
        store: &object_store_model::Model,
        key_range: IndexedDBKeyRange,
    ) -> Result<Option<Vec<u8>>, Error> {
        Self::get(connection, store, key_range, object_data_model::Column::Key)
    }

    fn get_item(
        connection: &Connection,
        store: &object_store_model::Model,
        key_range: IndexedDBKeyRange,
    ) -> Result<Option<Vec<u8>>, Error> {
        Self::get(connection, store, key_range, object_data_model::Column::Data)
    }

    fn get_all_keys(
        connection: &Connection,
        store: &object_store_model::Model,
        key_range: IndexedDBKeyRange,
        count: Option<u32>,
        reverse: bool,
    ) -> Result<Vec<IndexedDBKeyType>, Error> {
        let (sql, values) = Self::read_query(store.id, key_range, count, reverse)
            .column(object_data_model::Column::Key)
            .build_rusqlite(SqliteQueryBuilder);
        let mut stmt = connection.prepare_cached(&sql)?;
        stmt.query_map(&*values.as_params(), |row| {
            encoding::deserialize(row.get_ref(0)?.as_blob()?).ok_or(Error::InvalidQuery)
        })?
        .collect()
    }

    fn get_all_items(
        connection: &Connection,
        store: &object_store_model::Model,
        key_range: IndexedDBKeyRange,
        count: Option<u32>,
        reverse: bool,
    ) -> Result<Vec<Vec<u8>>, Error> {
        let (sql, values) = Self::read_query(store.id, key_range, count, reverse)
            .column(object_data_model::Column::Data)
            .build_rusqlite(SqliteQueryBuilder);
        let mut stmt = connection.prepare_cached(&sql)?;
        stmt.query_map(&*values.as_params(), |row| row.get(0))?
            .collect()
    }

    fn get_all_records(
        connection: &Connection,
        store: &object_store_model::Model,
        key_range: IndexedDBKeyRange,
        count: Option<u32>,
        reverse: bool,
    ) -> Result<Vec<IndexedDBRecord>, Error> {
        use object_data_model::Column;

        let (sql, values) = Self::read_query(store.id, key_range, count, reverse)
            .columns([Column::Key, Column::Data])
            .build_rusqlite(SqliteQueryBuilder);
        let mut stmt = connection.prepare_cached(&sql)?;
        stmt.query_map(&*values.as_params(), |row| {
            let key =
                encoding::deserialize(row.get_ref(0)?.as_blob()?).ok_or(Error::InvalidQuery)?;
            Ok(IndexedDBRecord {
                primary_key: key.clone(),
                key,
                value: row.get(1)?,
            })
        })?
        .collect()
    }

    fn cursor_record(
        connection: &Connection,
        store: &object_store_model::Model,
        key_range: IndexedDBKeyRange,
        reverse: bool,
        key_only: bool,
        offset: u32,
    ) -> Result<Option<IndexedDBRecord>, Error> {
        use object_data_model::Column;

        // Seek on the (object_store_id, key) primary key. Reissue the query at
        // each step so writes earlier in the transaction remain visible.
        let mut query = Self::read_query(store.id, key_range, None, reverse);
        query.column(Column::Key);
        if !key_only {
            query.column(Column::Data);
        }
        // SQLite requires LIMIT with OFFSET. Keep ordinary continue() seeks
        // free of the bound LIMIT that triggers a recompile on every step.
        if offset != 0 {
            query.limit(1).offset(u64::from(offset));
        }
        let (sql, values) = query.build_rusqlite(SqliteQueryBuilder);
        connection
            .prepare_cached(&sql)?
            .query_row(&*values.as_params(), |row| {
                let key =
                    encoding::deserialize(row.get_ref(0)?.as_blob()?).ok_or(Error::InvalidQuery)?;
                Ok(IndexedDBRecord {
                    primary_key: key.clone(),
                    key,
                    value: if key_only { Vec::new() } else { row.get(1)? },
                })
            })
            .optional()
    }

    fn index_info(db: &Connection, store_id: i32, name: &str) -> Result<(i64, bool), Error> {
        db.prepare_cached(
            "SELECT id, unique_index FROM object_store_index WHERE object_store_id = ? AND name = ?",
        )?
        .query_row(params![store_id, name], |row| Ok((row.get(0)?, row.get(1)?)))
    }

    fn index_query(
        db: &Connection,
        store_id: i32,
        name: &str,
        range: IndexedDBKeyRange,
        projection: &str,
    ) -> Result<(String, Vec<rusqlite::types::Value>), Error> {
        let (id, unique) = Self::index_info(db, store_id, name)?;
        let table = if unique {
            "unique_index_data"
        } else {
            "index_data"
        };
        let mut sql = format!("SELECT {projection} FROM {table} i WHERE index_id = ?");
        let mut args = vec![rusqlite::types::Value::Integer(id)];
        if let Some(key) = range.as_singleton() {
            sql.push_str(" AND value = ?");
            args.push(encoding::serialize(key).into());
        } else {
            if let Some(lower) = &range.lower {
                sql.push_str(if range.lower_open {
                    " AND value > ?"
                } else {
                    " AND value >= ?"
                });
                args.push(encoding::serialize(lower).into());
            }
            if let Some(upper) = &range.upper {
                sql.push_str(if range.upper_open {
                    " AND value < ?"
                } else {
                    " AND value <= ?"
                });
                args.push(encoding::serialize(upper).into());
            }
        }
        Ok((sql, args))
    }

    fn index_get(
        db: &Connection,
        store_id: i32,
        name: &str,
        range: IndexedDBKeyRange,
        key_only: bool,
    ) -> Result<Option<Vec<u8>>, Error> {
        let projection = if key_only {
            "object_data_key"
        } else {
            "(SELECT data FROM object_data d WHERE d.object_store_id = i.object_store_id AND d.key = i.object_data_key)"
        };
        let (mut sql, args) = Self::index_query(db, store_id, name, range, projection)?;
        sql.push_str(" ORDER BY value, object_data_key LIMIT 1");
        db.prepare_cached(&sql)?
            .query_row(rusqlite::params_from_iter(args), |row| row.get(0))
            .optional()
    }

    fn index_entries(
        db: &Connection,
        store_id: i32,
        name: &str,
        range: IndexedDBKeyRange,
        unique: bool,
    ) -> Result<(String, Vec<rusqlite::types::Value>), Error> {
        // Both unique directions return the lowest primary key for each value.
        let projection = if unique {
            "value, MIN(object_data_key) AS object_data_key"
        } else {
            "value, object_data_key"
        };
        Self::index_query(db, store_id, name, range, projection)
    }

    fn index_order(reverse: bool, unique: bool) -> &'static str {
        match (unique, reverse) {
            (true, true) => " ORDER BY value DESC",
            (true, false) => " ORDER BY value",
            (false, true) => " ORDER BY value DESC, object_data_key DESC",
            (false, false) => " ORDER BY value, object_data_key",
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn index_get_all<T>(
        db: &Connection,
        store_id: i32,
        name: &str,
        range: IndexedDBKeyRange,
        count: Option<u32>,
        reverse: bool,
        unique: bool,
        data_projection: Option<&str>,
        read: impl FnMut(&rusqlite::Row<'_>) -> Result<T, Error>,
    ) -> Result<Vec<T>, Error> {
        // Order and limit key-only reads in the grouping query so SQLite can
        // stop after the requested groups instead of sorting every group.
        let (mut sql, mut args) = if data_projection.is_some() {
            Self::index_entries(db, store_id, name, range, unique)?
        } else {
            let key = if unique { "MIN(object_data_key)" } else { "object_data_key" };
            Self::index_query(db, store_id, name, range, key)?
        };
        if unique {
            sql.push_str(" GROUP BY value");
        }
        if let Some(projection) = data_projection {
            args.push(i64::from(store_id).into());
            sql = format!(
                "SELECT {projection} FROM ({sql}) i
                 JOIN object_data d ON d.object_store_id = ? AND d.key = i.object_data_key"
            );
        }
        sql.push_str(Self::index_order(reverse, unique));
        if let Some(limit) = count.filter(|n| *n != 0) {
            sql.push_str(" LIMIT ?");
            args.push(i64::from(limit).into());
        }
        db.prepare_cached(&sql)?
            .query_map(rusqlite::params_from_iter(args), read)?
            .collect()
    }

    fn index_record(row: &rusqlite::Row<'_>, key_only: bool) -> Result<IndexedDBRecord, Error> {
        Ok(IndexedDBRecord {
            key: encoding::deserialize(row.get_ref(0)?.as_blob()?).ok_or(Error::InvalidQuery)?,
            primary_key: encoding::deserialize(row.get_ref(1)?.as_blob()?)
                .ok_or(Error::InvalidQuery)?,
            value: if key_only { Vec::new() } else { row.get(2)? },
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn index_cursor_record(
        db: &Connection,
        store_id: i32,
        name: &str,
        mut range: IndexedDBKeyRange,
        reverse: bool,
        unique: bool,
        key_only: bool,
        offset: u32,
        primary_bound: Option<IndexedDBKeyType>,
    ) -> Result<Option<IndexedDBRecord>, Error> {
        // Lift the starting bound to a pair without changing the opposite bound.
        let seek = primary_bound.and_then(|primary| {
            let (start, open) = if reverse {
                (&mut range.upper, &mut range.upper_open)
            } else {
                (&mut range.lower, &mut range.lower_open)
            };
            start.take().map(|key| (key, primary, *open))
        });
        let (mut sql, mut args) = Self::index_entries(db, store_id, name, range, unique)?;
        if let Some((start, primary, open)) = seek {
            sql.push_str(match (reverse, open) {
                (true, true) => " AND (value, object_data_key) < (?, ?)",
                (true, false) => " AND (value, object_data_key) <= (?, ?)",
                (false, true) => " AND (value, object_data_key) > (?, ?)",
                (false, false) => " AND (value, object_data_key) >= (?, ?)",
            });
            args.push(encoding::serialize(&start).into());
            args.push(encoding::serialize(&primary).into());
        }
        if unique {
            sql.push_str(" GROUP BY value");
        }
        sql.push_str(Self::index_order(reverse, unique));
        sql.push_str(" LIMIT 1 OFFSET ?");
        args.push(i64::from(offset).into());
        if !key_only {
            sql = format!(
                "SELECT i.value, i.object_data_key, d.data FROM ({sql}) i
                 JOIN object_data d ON d.object_store_id = ? AND d.key = i.object_data_key"
            );
            args.push(i64::from(store_id).into());
        }
        db.prepare_cached(&sql)?
            .query_row(rusqlite::params_from_iter(args), |row| {
                Self::index_record(row, key_only)
            })
            .optional()
    }

    // Apply the last batch and seek past it. Never wait for V8 on the manager thread.
    pub(crate) fn populate_index(
        &self,
        store: &str,
        index: &str,
        entries: Vec<(IndexedDBKeyType, Vec<IndexKey>)>,
    ) -> Result<Option<Vec<(IndexedDBKeyType, Vec<u8>)>>, Error> {
        let db = &self.connection;
        let store_id = db.query_row(
            "SELECT id FROM object_store WHERE name = ?",
            [store],
            |row| row.get(0),
        )?;
        let mut after = Vec::new();
        for (key, keys) in entries {
            after = encoding::serialize(&key);
            let update = IndexUpdate {
                name: index.to_owned(),
                keys,
            };
            if !Self::insert_index_entries(db, store_id, &key, &after, update)? {
                return Ok(None);
            }
        }
        let mut statement = db.prepare_cached(
            "SELECT key, data FROM object_data WHERE object_store_id = ? AND key > ? ORDER BY key LIMIT 128",
        )?;
        let mut rows = statement.query(params![store_id, after])?;
        let mut batch = Vec::new();
        let mut bytes = 0;
        while let Some(row) = rows.next()? {
            let key =
                encoding::deserialize(row.get_ref(0)?.as_blob()?).ok_or(Error::InvalidQuery)?;
            let data: Vec<u8> = row.get(1)?;
            bytes += data.len();
            batch.push((key, data));
            if bytes >= 1024 * 1024 {
                break;
            }
        }
        Ok(Some(batch))
    }

    // Returns false only when a unique value belongs to a different record.
    fn insert_index_entries(
        db: &Connection,
        store_id: i32,
        key: &IndexedDBKeyType,
        primary: &[u8],
        update: IndexUpdate,
    ) -> Result<bool, Error> {
        if update.keys.is_empty() {
            return Ok(true);
        }
        let (id, unique) = Self::index_info(db, store_id, &update.name)?;
        let mut insert = db.prepare_cached(if unique {
            // A multi-entry key may repeat within the same record.
            "INSERT INTO unique_index_data (index_id, value, object_store_id, object_data_key)
             VALUES (?, ?, ?, ?)
             ON CONFLICT(index_id, value) DO UPDATE SET object_data_key = excluded.object_data_key
             WHERE object_store_id = excluded.object_store_id AND object_data_key = excluded.object_data_key"
        } else {
            "INSERT INTO index_data (index_id, value, object_store_id, object_data_key)
             VALUES (?, ?, ?, ?) ON CONFLICT(index_id, value, object_data_key) DO NOTHING"
        })?;
        for entry in update.keys {
            let value = match entry {
                IndexKey::Key(value) => value,
                IndexKey::Generated => key.clone(),
                IndexKey::Compound(parts) => IndexedDBKeyType::Array(
                    parts
                        .into_iter()
                        .map(|part| part.unwrap_or_else(|| key.clone()))
                        .collect(),
                ),
            };
            if insert.execute(params![id, encoding::serialize(&value), store_id, primary])? == 0
                && unique
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn put_item(
        connection: &mut Connection,
        store: &object_store_model::Model,
        key: IndexedDBKeyType,
        value: Vec<u8>,
        should_overwrite: bool,
        key_generator_current_number: Option<i64>,
        indexes: Vec<IndexUpdate>,
    ) -> Result<PutItemResult, Error> {
        let sql = if should_overwrite {
            "INSERT INTO object_data (object_store_id, key, data) VALUES (?, ?, ?)
             ON CONFLICT(object_store_id, key) DO UPDATE SET data = excluded.data"
        } else {
            "INSERT INTO object_data (object_store_id, key, data) VALUES (?, ?, ?)
             ON CONFLICT(object_store_id, key) DO NOTHING"
        };
        let primary = encoding::serialize(&key);
        let insert = |db: &Connection| {
            db.prepare_cached(sql)?
                .execute(params![store.id, primary, value])
        };
        if indexes.is_empty() && key_generator_current_number.is_none() {
            return Ok(if insert(connection)? == 0 {
                PutItemResult::CannotOverwrite
            } else {
                PutItemResult::Key(key)
            });
        }
        // A canceled request error allows the transaction to continue. Roll back
        // the replacement, generator and all earlier index entries together.
        let savepoint = connection.savepoint()?;
        if should_overwrite && !indexes.is_empty() {
            // Fire the same cleanup trigger as delete, even for empty key lists.
            savepoint
                .prepare_cached("DELETE FROM object_data WHERE object_store_id = ? AND key = ?")?
                .execute(params![store.id, primary])?;
        }
        if insert(&savepoint)? == 0 {
            savepoint.finish()?;
            return Ok(PutItemResult::CannotOverwrite);
        }
        if let Some(next) = key_generator_current_number {
            savepoint
                .prepare_cached("UPDATE object_store SET auto_increment = ? WHERE id = ?")?
                .execute(params![next, store.id])?;
        }
        for update in indexes {
            if !Self::insert_index_entries(&savepoint, store.id, &key, &primary, update)? {
                savepoint.finish()?;
                return Ok(PutItemResult::CannotOverwrite);
            }
        }
        savepoint.commit()?;
        Ok(PutItemResult::Key(key))
    }

    fn delete_item(
        connection: &Connection,
        store: &object_store_model::Model,
        key_range: IndexedDBKeyRange,
    ) -> Result<(), Error> {
        let query = range_to_query(key_range);
        let (sql, values) = sea_query::Query::delete()
            .from_table(object_data_model::Column::Table)
            .and_where(query.and(Expr::col(object_data_model::Column::ObjectStoreId).is(store.id)))
            .build_rusqlite(SqliteQueryBuilder);
        connection.prepare(&sql)?.execute(&*values.as_params())?;
        Ok(())
    }

    fn clear(connection: &Connection, store: &object_store_model::Model) -> Result<(), Error> {
        connection.execute(
            "DELETE FROM object_data WHERE object_store_id = ?",
            params![store.id],
        )?;
        Ok(())
    }

    fn count(
        connection: &Connection,
        store: &object_store_model::Model,
        key_range: IndexedDBKeyRange,
    ) -> Result<usize, Error> {
        let query = range_to_query(key_range);
        let (sql, values) = sea_query::Query::select()
            .expr(Expr::col(object_data_model::Column::Key).count())
            .from(object_data_model::Column::Table)
            .and_where(query.and(Expr::col(object_data_model::Column::ObjectStoreId).is(store.id)))
            .build_rusqlite(SqliteQueryBuilder);
        connection
            .prepare_cached(&sql)?
            .query_row(&*values.as_params(), |row| row.get(0))
            .map(|count: i64| count as usize)
    }
}

impl KvsEngine for SqliteEngine {
    type Error = Error;

    fn create_store(
        &self,
        store_name: &str,
        key_path: Option<KeyPath>,
        auto_increment: bool,
    ) -> Result<CreateObjectResult, Self::Error> {
        let mut stmt = self
            .connection
            .prepare("SELECT * FROM object_store WHERE name = ?")?;
        if stmt.exists(params![store_name.to_string()])? {
            // Store already exists
            return Ok(CreateObjectResult::AlreadyExists);
        }
        self.connection.execute(
            "INSERT INTO object_store (name, key_path, auto_increment) VALUES (?, ?, ?)",
            params![
                store_name.to_string(),
                key_path.map(|v| postcard::to_stdvec(&v).unwrap()),
                auto_increment as i32
            ],
        )?;

        Ok(CreateObjectResult::Created)
    }

    fn rename_store(&self, old_name: &str, new_name: &str) -> Result<(), Error> {
        // Rows and indexes refer to the store by ID, so only its name changes.
        match self.connection.execute(
            "UPDATE object_store SET name = ? WHERE name = ?",
            params![new_name, old_name],
        )? {
            1 => Ok(()),
            0 => Err(Error::QueryReturnedNoRows),
            _ => Err(Error::QueryReturnedMoreThanOneRow),
        }
    }

    fn delete_store(&self, store_name: &str) -> Result<(), Self::Error> {
        // https://www.w3.org/TR/IndexedDB-3/#dom-idbdatabase-deleteobjectstore
        // Step 7. Destroy store.
        let object_store = Self::object_store_by_name(&self.connection, store_name)?;

        self.connection.execute(
            "DELETE FROM object_store_index WHERE object_store_id = ?",
            params![object_store.id],
        )?;
        self.connection.execute(
            "DELETE FROM object_data WHERE object_store_id = ?",
            params![object_store.id],
        )?;
        let result = self.connection.execute(
            "DELETE FROM object_store WHERE id = ?",
            params![object_store.id],
        )?;
        if result == 0 {
            Err(Error::QueryReturnedNoRows)
        } else if result > 1 {
            Err(Error::QueryReturnedMoreThanOneRow)
        } else {
            Ok(())
        }
    }

    fn close_store(&self, _store_name: &str) -> Result<(), Self::Error> {
        // TODO: do something
        Ok(())
    }

    fn begin_upgrade(&mut self, txn: u64, version: u64) -> Result<(), Error> {
        if self.upgrade.is_some() {
            return Err(Error::InvalidQuery);
        }
        self.connection.execute_batch("BEGIN IMMEDIATE")?;
        self.upgrade = Some(txn);
        if let Err(error) = self.set_version(version) {
            self.abort_transaction(txn);
            return Err(error);
        }
        Ok(())
    }

    fn active_upgrade(&self) -> Option<u64> {
        // SQLite can roll back the whole transaction after a statement error.
        self.upgrade.filter(|_| !self.connection.is_autocommit())
    }

    fn commit_transaction(&mut self, txn: u64) -> Result<(), Error> {
        if self.upgrade == Some(txn) {
            if let Err(error) = self.connection.execute_batch("COMMIT") {
                self.abort_transaction(txn);
                return Err(error);
            }
            self.upgrade = None;
            return Ok(());
        }
        if let Some(session) = self.sessions.remove(&txn) {
            let session = session.try_recv().map_err(|_| Error::InvalidQuery)??;
            session.connection.execute_batch("COMMIT")?;
        }
        Ok(())
    }

    fn abort_transaction(&mut self, txn: u64) {
        if self.upgrade == Some(txn) {
            self.upgrade = None;
            if !self.connection.is_autocommit()
                && let Err(error) = self.connection.execute_batch("ROLLBACK")
            {
                warn!("Failed to roll back IndexedDB upgrade {txn}: {error}");
            }
            return;
        }
        // SQLite rolls back an uncommitted transaction on connection close.
        self.sessions.remove(&txn);
    }

    fn process_transaction(
        &mut self,
        txn: u64,
        transaction: KvsTransaction,
        on_complete: Box<dyn FnOnce() + Send + 'static>,
    ) {
        let run = |connection: &mut Connection,
                   last_store: &mut Option<object_store_model::Model>,
                   transaction: KvsTransaction| {
            for request in transaction.requests {
                if connection.is_autocommit() {
                    request.operation.notify_error(BackendError::Abort);
                    continue;
                }
                let object_store = match last_store {
                    Some(store) if store.name == request.store_name => store,
                    _ => match Self::object_store_by_name(connection, &request.store_name) {
                        Ok(store) => last_store.insert(store),
                        Err(Error::QueryReturnedNoRows) => {
                            request.operation.notify_error(BackendError::StoreNotFound);
                            continue;
                        },
                        Err(error) => {
                            request
                                .operation
                                .notify_error(BackendError::DbErr(format!("{error:?}")));
                            continue;
                        },
                    },
                };

                match request.operation {
                    AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                        callback,
                        key,
                        mut value,
                        indexes,
                        should_overwrite,
                    }) => {
                        let (key, key_generator_current_number) = match key {
                            Some(key) => {
                                let next = match &key {
                                    IndexedDBKeyType::Number(n)
                                        if object_store.auto_increment > 0 =>
                                    {
                                        let integer =
                                            n.min(MAX_GENERATED_KEY as f64).floor() as i64;
                                        (integer >= object_store.auto_increment)
                                            .then_some(integer + 1)
                                    },
                                    _ => None,
                                };
                                (key, next)
                            },
                            None => {
                                if object_store.auto_increment == 0 {
                                    if let Err(error) = callback.send(Err(BackendError::DbErr(
                                        "Missing key for PutItem request".to_string(),
                                    ))) {
                                        warn!(
                                            "Failed to send PutItem missing key error: {error:?}"
                                        );
                                    }
                                    continue;
                                }
                                // Check before conversion: 2^53 + 1 rounds back to 2^53.
                                if object_store.auto_increment > MAX_GENERATED_KEY {
                                    let _ = callback.send(Ok(PutItemResult::KeyGeneratorExhausted));
                                    continue;
                                }
                                // The clone was made before the writer could run. Append the
                                // generated key and serialized key path for injection on read.
                                if let Some(path) = &object_store.key_path {
                                    value.extend_from_slice(
                                        &object_store.auto_increment.to_le_bytes(),
                                    );
                                    value.extend_from_slice(path);
                                }
                                (
                                    IndexedDBKeyType::Number(object_store.auto_increment as f64),
                                    Some(object_store.auto_increment + 1),
                                )
                            },
                        };
                        let result = Self::put_item(
                            connection,
                            object_store,
                            key,
                            value,
                            should_overwrite,
                            key_generator_current_number,
                            indexes,
                        );
                        // A rejected write rolls back its generator update with the savepoint.
                        if let (Ok(PutItemResult::Key(_)), Some(next)) =
                            (&result, key_generator_current_number)
                        {
                            object_store.auto_increment = next;
                        }
                        let _ = callback
                            .send(result.map_err(|e| BackendError::DbErr(format!("{e:?}"))));
                    },
                    AsyncOperation::ReadOnly(AsyncReadOnlyOperation::IndexCount {
                        callback,
                        name,
                        range,
                    }) => {
                        let result = Self::index_query(
                            connection,
                            object_store.id,
                            &name,
                            range,
                            "COUNT(*)",
                        )
                        .and_then(|(sql, args)| {
                            connection
                                .prepare_cached(&sql)?
                                .query_row(rusqlite::params_from_iter(args), |row| row.get(0))
                        })
                        .map_err(|err| BackendError::DbErr(err.to_string()));
                        let _ = callback.send(result);
                    },
                    AsyncOperation::ReadOnly(AsyncReadOnlyOperation::IndexIterate {
                        callback,
                        name,
                        range,
                        reverse,
                        unique,
                        key_only,
                        offset,
                        primary_bound,
                    }) => {
                        let result = Self::index_cursor_record(
                            connection,
                            object_store.id,
                            &name,
                            range,
                            reverse,
                            unique,
                            key_only,
                            offset,
                            primary_bound,
                        )
                        .map_err(|err| BackendError::DbErr(err.to_string()));
                        let _ = callback.send(result);
                    },
                    AsyncOperation::ReadOnly(AsyncReadOnlyOperation::IndexGet {
                        callback,
                        name,
                        range,
                    }) => {
                        let result =
                            Self::index_get(connection, object_store.id, &name, range, false)
                                .map_err(|err| BackendError::DbErr(err.to_string()));
                        let _ = callback.send(result);
                    },
                    AsyncOperation::ReadOnly(AsyncReadOnlyOperation::IndexGetKey {
                        callback,
                        name,
                        range,
                    }) => {
                        let result =
                            Self::index_get(connection, object_store.id, &name, range, true)
                                .and_then(|key| {
                                    key.map(|bytes| {
                                        encoding::deserialize(&bytes).ok_or(Error::InvalidQuery)
                                    })
                                    .transpose()
                                })
                                .map_err(|err| BackendError::DbErr(err.to_string()));
                        let _ = callback.send(result);
                    },
                    AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetItem {
                        callback,
                        key_range,
                    }) => {
                        let _ = callback.send(
                            Self::get_item(connection, object_store, key_range)
                                .map_err(|e| BackendError::DbErr(format!("{:?}", e))),
                        );
                    },
                    AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllKeys {
                        callback,
                        index,
                        key_range,
                        count,
                        reverse,
                        unique,
                    }) => {
                        let result = match index {
                            Some(name) => Self::index_get_all(
                                connection,
                                object_store.id,
                                &name,
                                key_range,
                                count,
                                reverse,
                                unique,
                                None,
                                |row| {
                                    encoding::deserialize(row.get_ref(0)?.as_blob()?)
                                        .ok_or(Error::InvalidQuery)
                                },
                            ),
                            None => Self::get_all_keys(
                                connection,
                                object_store,
                                key_range,
                                count,
                                reverse,
                            ),
                        };
                        let _ = callback
                            .send(result.map_err(|e| BackendError::DbErr(format!("{e:?}"))));
                    },
                    AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllItems {
                        callback,
                        index,
                        key_range,
                        count,
                        reverse,
                        unique,
                    }) => {
                        let result = match index {
                            Some(name) => Self::index_get_all(
                                connection,
                                object_store.id,
                                &name,
                                key_range,
                                count,
                                reverse,
                                unique,
                                Some("d.data"),
                                |row| row.get(0),
                            ),
                            None => Self::get_all_items(
                                connection,
                                object_store,
                                key_range,
                                count,
                                reverse,
                            ),
                        };
                        let _ = callback
                            .send(result.map_err(|e| BackendError::DbErr(format!("{e:?}"))));
                    },
                    AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllRecords {
                        callback,
                        index,
                        key_range,
                        count,
                        reverse,
                        unique,
                    }) => {
                        let result = match index {
                            Some(name) => Self::index_get_all(
                                connection,
                                object_store.id,
                                &name,
                                key_range,
                                count,
                                reverse,
                                unique,
                                Some("i.value, i.object_data_key, d.data"),
                                |row| Self::index_record(row, false),
                            ),
                            None => Self::get_all_records(
                                connection,
                                object_store,
                                key_range,
                                count,
                                reverse,
                            ),
                        };
                        let _ = callback
                            .send(result.map_err(|e| BackendError::DbErr(format!("{e:?}"))));
                    },
                    AsyncOperation::ReadWrite(AsyncReadWriteOperation::RemoveItem {
                        callback,
                        key_range,
                    }) => {
                        let _ = callback.send(
                            Self::delete_item(connection, object_store, key_range)
                                .map_err(|e| BackendError::DbErr(format!("{:?}", e))),
                        );
                    },
                    AsyncOperation::ReadOnly(AsyncReadOnlyOperation::Count {
                        callback,
                        key_range,
                    }) => {
                        let _ = callback.send(
                            Self::count(connection, object_store, key_range)
                                .map(|r| r as u64)
                                .map_err(|e| BackendError::DbErr(format!("{:?}", e))),
                        );
                    },
                    AsyncOperation::ReadOnly(AsyncReadOnlyOperation::Iterate {
                        callback,
                        key_range,
                        reverse,
                        key_only,
                        offset,
                    }) => {
                        let _ = callback.send(
                            Self::cursor_record(
                                connection,
                                object_store,
                                key_range,
                                reverse,
                                key_only,
                                offset,
                            )
                            .map_err(|e| BackendError::DbErr(format!("{:?}", e))),
                        );
                    },
                    AsyncOperation::ReadWrite(AsyncReadWriteOperation::Clear(sender)) => {
                        let _ = sender.send(
                            Self::clear(connection, object_store)
                                .map_err(|e| BackendError::DbErr(format!("{:?}", e))),
                        );
                    },
                    AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetKey {
                        callback,
                        key_range,
                    }) => {
                        let _ = callback.send(
                            Self::get_key(connection, object_store, key_range)
                                .map(|key| key.map(|k| encoding::deserialize(&k).unwrap()))
                                .map_err(|e| BackendError::DbErr(format!("{:?}", e))),
                        );
                    },
                }
            }
        };

        if transaction.mode == IndexedDBTxnMode::Versionchange {
            if self.active_upgrade() == Some(txn) {
                // Upgrade callbacks can rename or replace stores between batches.
                run(&mut self.connection, &mut None, transaction);
            } else {
                for request in transaction.requests {
                    request.operation.notify_error(BackendError::Abort);
                }
            }
            on_complete();
            return;
        }

        let (pool, begin) = if transaction.mode == IndexedDBTxnMode::Readonly {
            (&self.read_pool, "BEGIN")
        } else {
            (&self.write_pool, "BEGIN IMMEDIATE")
        };
        let path = self.db_path.clone();
        let (sender, receiver) = mpsc::channel();
        let previous = self.sessions.insert(txn, receiver);
        pool.spawn(move || {
            let mut opened = match previous {
                Some(session) => session.try_recv().unwrap_or(Err(Error::InvalidQuery)),
                None => Connection::open(path).and_then(|connection| {
                    connection.execute_batch(begin)?;
                    Ok(Session {
                        connection,
                        last_store: None,
                    })
                }),
            };
            match &mut opened {
                Ok(session) => run(&mut session.connection, &mut session.last_store, transaction),
                Err(error) => {
                    for request in transaction.requests {
                        request
                            .operation
                            .notify_error(BackendError::DbErr(format!("{error:?}")));
                    }
                },
            }
            let _ = sender.send(opened);
            on_complete();
        });
    }

    #[cfg(test)]
    fn key_generator_current_number(&self, store_name: &str) -> Option<i64> {
        self.connection
            .prepare("SELECT * FROM object_store WHERE name = ?")
            .and_then(|mut stmt| {
                stmt.query_row(params![store_name.to_string()], |r| {
                    let object_store = object_store_model::Model::try_from(r).unwrap();
                    Ok(object_store.auto_increment)
                })
            })
            .optional()
            .unwrap()
            .and_then(|current_number| (current_number != 0).then_some(current_number))
    }

    fn object_store_names(&self) -> Result<Vec<String>, Self::Error> {
        let mut stmt = self.connection.prepare("SELECT name FROM object_store")?;
        stmt.query_map([], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()
    }

    fn store_definition(&self, store_name: &str) -> Result<IndexedDBObjectStore, Self::Error> {
        let object_store = Self::object_store_by_name(&self.connection, store_name)?;
        let decode = |bytes: &[u8]| {
            postcard::from_bytes(bytes).map_err(|err| {
                Error::FromSqlConversionFailure(2, rusqlite::types::Type::Blob, Box::new(err))
            })
        };

        let mut stmt = self
            .connection
            .prepare("SELECT * FROM object_store_index WHERE object_store_id = ?")?;
        let indexes = stmt
            .query_map(params![object_store.id], |row| {
                let model = object_store_index_model::Model::try_from(row)?;
                Ok(IndexedDBIndex {
                    name: model.name,
                    key_path: decode(&model.key_path)?,
                    unique: model.unique_index,
                    multi_entry: model.multi_entry_index,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(IndexedDBObjectStore {
            key_path: object_store.key_path.as_deref().map(decode).transpose()?,
            has_key_generator: object_store.auto_increment != 0,
            indexes,
        })
    }

    fn create_index(
        &self,
        store_name: &str,
        index_name: String,
        key_path: KeyPath,
        unique: bool,
        multi_entry: bool,
    ) -> Result<CreateObjectResult, Self::Error> {
        let object_store = self.connection.query_row(
            "SELECT * FROM object_store WHERE name = ?",
            params![store_name.to_string()],
            |row| object_store_model::Model::try_from(row),
        )?;

        let index_exists: bool = self.connection.query_row(
            "SELECT EXISTS(SELECT * FROM object_store_index WHERE name = ? AND object_store_id = ?)",
            params![index_name, object_store.id],
            |row| row.get(0),
        )?;
        if index_exists {
            return Ok(CreateObjectResult::AlreadyExists);
        }

        self.connection.execute(
            "INSERT INTO object_store_index (object_store_id, name, key_path, unique_index, multi_entry_index)\
            VALUES (?, ?, ?, ?, ?)",
            params![
                object_store.id,
                index_name,
                postcard::to_stdvec(&key_path).unwrap(),
                unique,
                multi_entry,
            ],
        )?;
        Ok(CreateObjectResult::Created)
    }

    fn delete_index(&self, store_name: &str, index_name: String) -> Result<(), Self::Error> {
        let object_store = self.connection.query_row(
            "SELECT * FROM object_store WHERE name = ?",
            params![store_name.to_string()],
            |r| Ok(object_store_model::Model::try_from(r).unwrap()),
        )?;

        // Delete the index if it exists
        let _ = self.connection.execute(
            "DELETE FROM object_store_index WHERE name = ? AND object_store_id = ?",
            params![index_name, object_store.id],
        )?;
        Ok(())
    }

    fn rename_index(&self, store_name: &str, old_name: &str, new_name: &str) -> Result<(), Error> {
        match self.connection.execute(
            "UPDATE object_store_index SET name = ? WHERE name = ?
             AND object_store_id = (SELECT id FROM object_store WHERE name = ?)",
            params![new_name, old_name, store_name],
        )? {
            1 => Ok(()),
            0 => Err(Error::QueryReturnedNoRows),
            _ => Err(Error::QueryReturnedMoreThanOneRow),
        }
    }

    fn version(&self) -> Result<u64, Self::Error> {
        let version: i64 =
            self.connection
                .query_row("SELECT version FROM database LIMIT 1", [], |row| row.get(0))?;
        Ok(u64::from_ne_bytes(version.to_ne_bytes()))
    }

    fn set_version(&self, version: u64) -> Result<(), Self::Error> {
        let rows_affected = self.connection.execute(
            "UPDATE database SET version = ?",
            params![i64::from_ne_bytes(version.to_ne_bytes())],
        )?;
        if rows_affected == 0 {
            return Err(Error::QueryReturnedNoRows);
        }
        Ok(())
    }
}

fn get_db_status(connection: &Connection, op: i32) -> Result<i32, i32> {
    let mut p_curr = 0;
    let mut p_hiwater = 0;
    let res = unsafe {
        rusqlite::ffi::sqlite3_db_status(connection.handle(), op, &mut p_curr, &mut p_hiwater, 0)
    };
    if res != 0 { Err(res) } else { Ok(p_curr) }
}

impl MallocSizeOf for SqliteEngine {
    fn size_of(&self, ops: &mut MallocSizeOfOps) -> usize {
        // 48 KB (3.3.1 at https://sqlite.org/malloc.html)
        const DEFAULT_LOOKASIDE_SIZE: usize = 48 * 1024;
        self.created_db_path.size_of(ops) +
            DEFAULT_LOOKASIDE_SIZE +
            get_db_status(
                &self.connection,
                rusqlite::ffi::SQLITE_DBSTATUS_CACHE_USED_SHARED,
            )
            .unwrap_or_default() as usize +
            get_db_status(&self.connection, rusqlite::ffi::SQLITE_DBSTATUS_SCHEMA_USED)
                .unwrap_or_default() as usize +
            get_db_status(&self.connection, rusqlite::ffi::SQLITE_DBSTATUS_STMT_USED)
                .unwrap_or_default() as usize
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::Arc;

    use profile_traits::generic_callback::GenericCallback;
    use profile_traits::time::ProfilerChan;
    use serde::{Deserialize, Serialize};
    use servo_base::generic_channel::{self, GenericReceiver, GenericSender};
    use servo_base::id::{PIPELINE_NAMESPACE, PipelineNamespace, PipelineNamespaceId, WebViewId};
    use servo_base::threadpool::ThreadPool;
    use servo_url::ImmutableOrigin;
    use storage_traits::client_storage::{
        ClientStorageThreadHandle, StorageIdentifier, StorageProxyMap, StorageType,
    };
    use storage_traits::indexeddb::{
        AsyncOperation, AsyncReadOnlyOperation, AsyncReadWriteOperation, CreateObjectResult,
        IndexedDBKeyRange, IndexedDBKeyType, IndexedDBTxnMode, KeyPath, PutItemResult,
    };
    use url::Host;

    use crate::ClientStorageThreadFactory;
    use crate::indexeddb::IndexedDBDescription;
    use crate::indexeddb::engines::sqlite::encoding;
    use crate::indexeddb::engines::{KvsEngine, KvsOperation, KvsTransaction, SqliteEngine};

    fn install_test_namespace() {
        PipelineNamespace::install(PipelineNamespaceId(1));
    }

    fn test_origin() -> ImmutableOrigin {
        ImmutableOrigin::Tuple(
            "test_origin".to_string(),
            Host::Domain("localhost".to_string()),
            80,
        )
    }

    fn get_pool() -> Arc<ThreadPool> {
        ThreadPool::global()
    }

    fn create_db(
        db_name: String,
    ) -> (
        tempfile::TempDir,
        PathBuf,
        bool,
        StorageProxyMap,
        ClientStorageThreadHandle,
    ) {
        if PIPELINE_NAMESPACE.get().is_none() {
            install_test_namespace();
        }
        let tmp_dir = tempfile::tempdir().unwrap();
        let handle: ClientStorageThreadHandle =
            ClientStorageThreadFactory::new(Some(tmp_dir.path().to_path_buf()), true);

        let storage_proxy_map = handle
            .obtain_a_storage_bottle_map(
                StorageType::Local,
                Some(WebViewId::new(servo_base::id::TEST_PAINTER_ID)),
                StorageIdentifier::IndexedDB,
                test_origin(),
            )
            .recv()
            .unwrap()
            .unwrap();
        let (path, created) = handle
            .create_database(storage_proxy_map.bottle_id, db_name)
            .recv()
            .unwrap()
            .unwrap();
        (tmp_dir, path, created, storage_proxy_map, handle)
    }

    #[test]
    fn test_cycle() {
        let (_temp_dir, path, created, proxy_map, handle) = create_db("test_db".to_string());
        let thread_pool = get_pool();
        // Test create
        let db = SqliteEngine::new(
            path.clone(),
            created,
            &IndexedDBDescription {
                name: "test_db".to_string(),
                origin: test_origin(),
            },
            thread_pool.clone(),
        )
        .unwrap();
        drop(db);

        // Test open
        let db = SqliteEngine::new(
            path,
            created,
            &IndexedDBDescription {
                name: "test_db".to_string(),
                origin: test_origin(),
            },
            thread_pool.clone(),
        )
        .unwrap();
        let version = db.version().expect("Failed to get version");
        assert_eq!(version, 0);
        db.set_version(5).unwrap();
        let new_version = db.version().expect("Failed to get new version");
        assert_eq!(new_version, 5);
        drop(db);
        handle
            .delete_database(proxy_map.bottle_id, "test_db".to_string())
            .recv()
            .unwrap()
            .expect("Failed to delete database");
    }

    #[test]
    fn test_create_store() {
        let (_temp_dir, path, created, _proxy_map, _handle) = create_db("test_db".to_string());
        let thread_pool = get_pool();
        let db = SqliteEngine::new(
            path,
            created,
            &IndexedDBDescription {
                name: "test_db".to_string(),
                origin: test_origin(),
            },
            thread_pool,
        )
        .unwrap();
        let store_name = "test_store";
        let result = db.create_store(store_name, None, true);
        assert!(result.is_ok());
        let create_result = result.unwrap();
        assert_eq!(create_result, CreateObjectResult::Created);
        // Try to create the same store again
        let result = db.create_store(store_name, None, false);
        assert!(result.is_ok());
        let create_result = result.unwrap();
        assert_eq!(create_result, CreateObjectResult::AlreadyExists);
        // Ensure store was not overwritten
        assert!(db.key_generator_current_number(store_name).is_some());
    }

    #[test]
    fn test_create_store_empty_name() {
        let (_temp_dir, path, created, _proxy_map, _handle) = create_db("test_db".to_string());
        let thread_pool = get_pool();
        let db = SqliteEngine::new(
            path,
            created,
            &IndexedDBDescription {
                name: "test_db".to_string(),
                origin: test_origin(),
            },
            thread_pool,
        )
        .unwrap();
        let store_name = "";
        let result = db.create_store(store_name, None, true);
        assert!(result.is_ok());
        let create_result = result.unwrap();
        assert_eq!(create_result, CreateObjectResult::Created);
    }

    #[test]
    fn test_injection() {
        let (_temp_dir, path, created, _proxy_map, _handle) = create_db("test_db".to_string());
        let thread_pool = get_pool();
        let db = SqliteEngine::new(
            path,
            created,
            &IndexedDBDescription {
                name: "test_db".to_string(),
                origin: test_origin(),
            },
            thread_pool,
        )
        .unwrap();
        // Create a normal store
        let store_name1 = "test_store";
        let result = db.create_store(store_name1, None, true);
        assert!(result.is_ok());
        let create_result = result.unwrap();
        assert_eq!(create_result, CreateObjectResult::Created);
        // Injection
        let store_name2 = "' OR 1=1 -- -";
        let result = db.create_store(store_name2, None, false);
        assert!(result.is_ok());
        let create_result = result.unwrap();
        assert_eq!(create_result, CreateObjectResult::Created);
    }

    #[test]
    fn test_key_path() {
        let (_temp_dir, path, created, _proxy_map, _handle) = create_db("test_db".to_string());
        let thread_pool = get_pool();
        let db = SqliteEngine::new(
            path,
            created,
            &IndexedDBDescription {
                name: "test_db".to_string(),
                origin: test_origin(),
            },
            thread_pool,
        )
        .unwrap();
        let store_name = "test_store";
        let result = db.create_store(store_name, Some(KeyPath::String("test".to_string())), true);
        assert!(result.is_ok());
        assert_eq!(
            db.store_definition(store_name).unwrap().key_path,
            Some(KeyPath::String("test".to_string()))
        );
    }

    #[test]
    fn test_delete_store() {
        let (_temp_dir, path, created, _proxy_map, _handle) = create_db("test_db".to_string());
        let thread_pool = get_pool();
        let db = SqliteEngine::new(
            path,
            created,
            &IndexedDBDescription {
                name: "test_db".to_string(),
                origin: test_origin(),
            },
            thread_pool,
        )
        .unwrap();
        db.create_store("test_store", None, false)
            .expect("Failed to create store");
        // Delete the store
        db.delete_store("test_store")
            .expect("Failed to delete store");
        // Try to delete the same store again
        let result = db.delete_store("test_store");
        assert!(result.is_err());
        // Try to delete a non-existing store
        let result = db.delete_store("test_store");
        // Should work as per spec
        assert!(result.is_err());
    }

    #[test]
    fn test_delete_store_removes_store_records() {
        let (_temp_dir, path, created, _proxy_map, _handle) = create_db("test_db".to_string());
        let thread_pool = get_pool();
        let mut db = SqliteEngine::new(
            path,
            created,
            &IndexedDBDescription {
                name: "test_db".to_string(),
                origin: test_origin(),
            },
            thread_pool,
        )
        .unwrap();

        db.create_store("test_store", None, false)
            .expect("Failed to create store");
        let object_store = SqliteEngine::object_store_by_name(&db.connection, "test_store")
            .expect("Failed to fetch store metadata");
        SqliteEngine::put_item(
            &mut db.connection,
            &object_store,
            IndexedDBKeyType::Number(1.0),
            vec![1, 2, 3],
            true,
            None,
            vec![],
        )
        .expect("Failed to insert item");

        let row_count_before: i64 = db
            .connection
            .query_row(
                "SELECT COUNT(*) FROM object_data WHERE object_store_id = ?",
                rusqlite::params![object_store.id],
                |row| row.get(0),
            )
            .expect("Failed to count rows before delete");
        assert_eq!(row_count_before, 1);

        db.delete_store("test_store")
            .expect("Failed to delete store");

        let row_count_after: i64 = db
            .connection
            .query_row(
                "SELECT COUNT(*) FROM object_data WHERE object_store_id = ?",
                rusqlite::params![object_store.id],
                |row| row.get(0),
            )
            .expect("Failed to count rows after delete");
        assert_eq!(row_count_after, 0);
    }

    #[test]
    fn test_async_operations() {
        fn get_channel<T>() -> (GenericSender<T>, GenericReceiver<T>)
        where
            T: for<'de> Deserialize<'de> + Serialize,
        {
            generic_channel::channel().unwrap()
        }

        fn get_callback<T>(chan: GenericSender<T>) -> GenericCallback<T>
        where
            T: for<'de> Deserialize<'de> + Serialize + Send + Sync,
        {
            GenericCallback::new(ProfilerChan(None), move |r| {
                assert!(chan.send(r.unwrap()).is_ok());
            })
            .expect("Could not construct callback")
        }

        let (_temp_dir, path, created, _proxy_map, _handle) = create_db("test_db".to_string());
        let thread_pool = get_pool();
        let mut db = SqliteEngine::new(
            path,
            created,
            &IndexedDBDescription {
                name: "test_db".to_string(),
                origin: test_origin(),
            },
            thread_pool,
        )
        .unwrap();
        let store_name = "test_store";
        db.create_store(store_name, None, false)
            .expect("Failed to create store");
        let put = get_channel();
        let put2 = get_channel();
        let put3 = get_channel();
        let put_dup = get_channel();
        let put_overwrite = get_channel();
        let get_item_some = get_channel();
        let get_item_none = get_channel();
        let get_all_items = get_channel();
        let count = get_channel();
        let remove = get_channel();
        let clear = get_channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        db.process_transaction(
            1,
            KvsTransaction {
                mode: IndexedDBTxnMode::Readwrite,
                requests: VecDeque::from(vec![
                    KvsOperation {
                        store_name: store_name.to_owned(),
                        operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                            callback: get_callback(put.0),
                            indexes: vec![],
                            key: Some(IndexedDBKeyType::Number(1.0)),
                            value: vec![1, 2, 3],
                            should_overwrite: false,
                        }),
                    },
                    KvsOperation {
                        store_name: store_name.to_owned(),
                        operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                            callback: get_callback(put2.0),
                            indexes: vec![],
                            key: Some(IndexedDBKeyType::String("2.0".to_string())),
                            value: vec![4, 5, 6],
                            should_overwrite: false,
                        }),
                    },
                    KvsOperation {
                        store_name: store_name.to_owned(),
                        operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                            callback: get_callback(put3.0),
                            indexes: vec![],
                            key: Some(IndexedDBKeyType::Array(vec![
                                IndexedDBKeyType::String("3".to_string()),
                                IndexedDBKeyType::Number(0.0),
                            ])),
                            value: vec![7, 8, 9],
                            should_overwrite: false,
                        }),
                    },
                    // Try to put a duplicate key without overwrite
                    KvsOperation {
                        store_name: store_name.to_owned(),
                        operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                            callback: get_callback(put_dup.0),
                            indexes: vec![],
                            key: Some(IndexedDBKeyType::Number(1.0)),
                            value: vec![10, 11, 12],
                            should_overwrite: false,
                        }),
                    },
                    KvsOperation {
                        store_name: store_name.to_owned(),
                        operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                            callback: get_callback(put_overwrite.0),
                            indexes: vec![],
                            key: Some(IndexedDBKeyType::Number(1.0)),
                            value: vec![13, 14, 15],
                            should_overwrite: true,
                        }),
                    },
                    KvsOperation {
                        store_name: store_name.to_owned(),
                        operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetItem {
                            callback: get_callback(get_item_some.0),
                            key_range: IndexedDBKeyRange::only(IndexedDBKeyType::Number(1.0)),
                        }),
                    },
                    KvsOperation {
                        store_name: store_name.to_owned(),
                        operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetItem {
                            callback: get_callback(get_item_none.0),
                            key_range: IndexedDBKeyRange::only(IndexedDBKeyType::Number(5.0)),
                        }),
                    },
                    KvsOperation {
                        store_name: store_name.to_owned(),
                        operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllItems {
                            callback: get_callback(get_all_items.0),
                            index: None,
                            unique: false,
                            key_range: IndexedDBKeyRange::lower_bound(
                                IndexedDBKeyType::Number(0.0),
                                false,
                            ),
                            count: None,
                            reverse: false,
                        }),
                    },
                    KvsOperation {
                        store_name: store_name.to_owned(),
                        operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::Count {
                            callback: get_callback(count.0),
                            key_range: IndexedDBKeyRange::only(IndexedDBKeyType::Number(1.0)),
                        }),
                    },
                    KvsOperation {
                        store_name: store_name.to_owned(),
                        operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::RemoveItem {
                            callback: get_callback(remove.0),
                            key_range: IndexedDBKeyRange::only(IndexedDBKeyType::Number(1.0)),
                        }),
                    },
                    KvsOperation {
                        store_name: store_name.to_owned(),
                        operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::Clear(
                            get_callback(clear.0),
                        )),
                    },
                ]),
            },
            Box::new(move || {
                let _ = done_tx.send(());
            }),
        );
        let _ = done_rx.recv().unwrap();
        db.commit_transaction(1).unwrap();
        put.1.recv().unwrap().unwrap();
        put2.1.recv().unwrap().unwrap();
        put3.1.recv().unwrap().unwrap();
        let err = put_dup.1.recv().unwrap().unwrap();
        assert_eq!(err, PutItemResult::CannotOverwrite);
        let overwritten = put_overwrite.1.recv().unwrap().unwrap();
        assert_eq!(
            overwritten,
            PutItemResult::Key(IndexedDBKeyType::Number(1.0))
        );
        let get_result = get_item_some.1.recv().unwrap();
        let value = get_result.unwrap();
        assert_eq!(value, Some(vec![13, 14, 15]));
        let get_result = get_item_none.1.recv().unwrap();
        let value = get_result.unwrap();
        assert_eq!(value, None);
        let all_items = get_all_items.1.recv().unwrap().unwrap();
        assert_eq!(all_items.len(), 3);
        // Check that all three items are present
        assert!(all_items.contains(&vec![13, 14, 15]));
        assert!(all_items.contains(&vec![4, 5, 6]));
        assert!(all_items.contains(&vec![7, 8, 9]));
        let amount = count.1.recv().unwrap().unwrap();
        assert_eq!(amount, 1);
        remove.1.recv().unwrap().unwrap();
        clear.1.recv().unwrap().unwrap();
    }

    #[test]
    fn upgrade_cannot_commit_after_sqlite_rolls_back_the_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let description = IndexedDBDescription {
            name: "test_db".into(),
            origin: test_origin(),
        };
        let mut db =
            SqliteEngine::new(dir.path().to_owned(), true, &description, get_pool()).unwrap();
        db.begin_upgrade(1, 1).unwrap();
        db.connection
            .execute_batch(
                "CREATE TEMP TRIGGER fail_create BEFORE INSERT ON object_store
             BEGIN SELECT RAISE(ROLLBACK, 'failed'); END;",
            )
            .unwrap();
        assert!(db.create_store("books", None, false).is_err());
        assert_eq!(db.active_upgrade(), None);
        assert!(db.commit_transaction(1).is_err());
        assert_eq!(db.version().unwrap(), 0);

        db.begin_upgrade(2, 1).unwrap();
        db.abort_transaction(1);
        assert_eq!(db.active_upgrade(), Some(2));
        db.create_store("books", None, false).unwrap();
        db.commit_transaction(2).unwrap();
        assert_eq!(db.version().unwrap(), 1);
    }

    #[test]
    fn failed_generator_update_rolls_back_only_its_request() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        super::create::create_tables(&db).unwrap();
        db.execute_batch("BEGIN; INSERT INTO object_store (name, auto_increment) VALUES ('s', 1);
            CREATE TRIGGER fail_update BEFORE UPDATE ON object_store BEGIN SELECT RAISE(ABORT, 'failed'); END;").unwrap();
        let store = SqliteEngine::object_store_by_name(&db, "s").unwrap();
        let key = IndexedDBKeyType::Number(1.0);
        assert!(
            SqliteEngine::put_item(
                &mut db,
                &store,
                key.clone(),
                vec![9],
                false,
                Some(2),
                vec![]
            )
            .is_err()
        );
        db.execute_batch("DROP TRIGGER fail_update").unwrap();
        assert_eq!(
            SqliteEngine::put_item(&mut db, &store, key.clone(), vec![8], false, Some(2), vec![])
                .unwrap(),
            PutItemResult::Key(key)
        );
        db.execute_batch("COMMIT").unwrap();
    }

    fn indexed_db() -> rusqlite::Connection {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        super::create::create_tables(&db).unwrap();
        db.execute_batch(
            "BEGIN;
             INSERT INTO object_store (id, name, auto_increment) VALUES (1, 'a', 1), (2, 'b', 1);
             INSERT INTO object_store_index
                 (object_store_id, name, key_path, unique_index, multi_entry_index)
             VALUES (1, 'tags', X'', 0, 1), (1, 'code', X'', 1, 1), (2, 'code', X'', 1, 1);",
        )
        .unwrap();
        db
    }

    fn duplicate_tags() -> (rusqlite::Connection, i32) {
        use storage_traits::indexeddb::{IndexKey, IndexUpdate, IndexedDBKeyType::Number};

        let mut db = indexed_db();
        let store = SqliteEngine::object_store_by_name(&db, "a").unwrap();
        for (id, tag) in [(4u8, 10.), (2, 10.), (3, 20.), (1, 20.)] {
            SqliteEngine::put_item(
                &mut db,
                &store,
                Number(id.into()),
                vec![id],
                false,
                None,
                vec![IndexUpdate {
                    name: "tags".into(),
                    keys: vec![IndexKey::Key(Number(tag))],
                }],
            )
            .unwrap();
        }
        (db, store.id)
    }

    #[test]
    fn index_bulk_reads_group_before_reversing_and_limiting() {
        use storage_traits::indexeddb::IndexedDBKeyType::Number;

        let (db, store_id) = duplicate_tags();
        for (reverse, unique, count, expected) in [
            (false, false, None, vec![2, 4, 1, 3]),
            (true, false, Some(2), vec![3, 1]),
            (false, true, Some(0), vec![2, 1]),
            (true, true, Some(1), vec![1]),
        ] {
            let keys = SqliteEngine::index_get_all(
                &db,
                store_id,
                "tags",
                Default::default(),
                count,
                reverse,
                unique,
                None,
                |row| Ok(encoding::deserialize(row.get_ref(0)?.as_blob()?).unwrap()),
            )
            .unwrap();
            assert_eq!(
                keys,
                expected
                    .into_iter()
                    .map(|id| Number(id.into()))
                    .collect::<Vec<_>>()
            );
        }
        let records = SqliteEngine::index_get_all(
            &db,
            store_id,
            "tags",
            IndexedDBKeyRange::only(Number(20.)),
            None,
            true,
            true,
            Some("i.value, i.object_data_key, d.data"),
            |row| SqliteEngine::index_record(row, false),
        )
        .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].key, Number(20.));
        assert_eq!(records[0].primary_key, Number(1.));
        assert_eq!(records[0].value, vec![1]);
    }

    #[test]
    fn index_cursor_seeks_duplicates_and_advances_in_direction_order() {
        use storage_traits::indexeddb::IndexedDBKeyType::Number;

        let (db, store_id) = duplicate_tags();
        let read = |range, reverse, unique, key_only, offset, after: Option<f64>| {
            SqliteEngine::index_cursor_record(
                &db,
                store_id,
                "tags",
                range,
                reverse,
                unique,
                key_only,
                offset,
                after.map(Number),
            )
            .unwrap()
            .map(|record| (record.key, record.primary_key, record.value))
        };
        let forward = IndexedDBKeyRange::lower_bound(Number(10.), true);
        let backward = IndexedDBKeyRange::upper_bound(Number(20.), true);
        assert_eq!(
            read(forward.clone(), false, false, false, 0, Some(2.)),
            Some((Number(10.), Number(4.), vec![4]))
        );
        assert_eq!(
            read(forward, false, false, true, 1, Some(2.)),
            Some((Number(20.), Number(1.), vec![]))
        );
        assert_eq!(
            read(backward.clone(), true, false, false, 0, Some(3.)),
            Some((Number(20.), Number(1.), vec![1]))
        );
        assert_eq!(
            read(backward, true, false, false, 0, Some(1.)),
            Some((Number(10.), Number(4.), vec![4]))
        );
        assert_eq!(
            read(Default::default(), true, true, false, 0, None),
            Some((Number(20.), Number(1.), vec![1]))
        );
        assert_eq!(
            read(Default::default(), false, true, false, 1, None),
            Some((Number(20.), Number(1.), vec![1]))
        );
        let mut only = IndexedDBKeyRange::only(Number(10.));
        assert_eq!(
            read(only.clone(), true, false, true, 0, Some(4.)),
            Some((Number(10.), Number(4.), vec![]))
        );
        only.lower_open = true;
        assert_eq!(read(only, false, false, false, 0, Some(4.)), None);
    }

    #[test]
    fn unique_conflict_restores_record_indexes_and_generator() {
        use storage_traits::indexeddb::{IndexKey, IndexUpdate, IndexedDBKeyType::Number};

        let mut db = indexed_db();
        let store = SqliteEngine::object_store_by_name(&db, "a").unwrap();
        let put = |db: &mut rusqlite::Connection, id: f64, code: u8, next| {
            let updates = vec![
                IndexUpdate {
                    name: "tags".into(),
                    keys: vec![IndexKey::Compound(vec![Some(Number(code.into())), None])],
                },
                IndexUpdate {
                    name: "code".into(),
                    keys: vec![
                        IndexKey::Key(Number(code.into())),
                        IndexKey::Key(Number(code.into())),
                    ],
                },
            ];
            SqliteEngine::put_item(
                db,
                &store,
                Number(id),
                vec![code],
                true,
                next,
                updates,
            )
            .unwrap()
        };
        assert_eq!(put(&mut db, 1., 7, Some(2)), PutItemResult::Key(Number(1.)));
        assert_eq!(put(&mut db, 2., 8, Some(3)), PutItemResult::Key(Number(2.)));
        assert_eq!(put(&mut db, 2., 7, None), PutItemResult::CannotOverwrite);
        assert_eq!(put(&mut db, 3., 8, Some(4)), PutItemResult::CannotOverwrite);
        assert_eq!(
            SqliteEngine::object_store_by_name(&db, "a")
                .unwrap()
                .auto_increment,
            3
        );
        let read = |id| {
            SqliteEngine::get_item(&db, &store, IndexedDBKeyRange::only(Number(id))).unwrap()
        };
        assert_eq!(read(2.), Some(vec![8]));
        assert_eq!(read(3.), None);
        let tag: Vec<u8> = db
            .query_row(
                "SELECT value FROM index_data WHERE object_data_key = ?",
                [encoding::serialize(&Number(2.))],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            tag,
            encoding::serialize(&IndexedDBKeyType::Array(vec![Number(8.), Number(2.)]))
        );
        assert_eq!(put(&mut db, 2., 8, None), PutItemResult::Key(Number(2.)));
        db.execute_batch("COMMIT").unwrap();
    }

    #[test]
    fn index_cleanup_is_scoped_to_the_record_and_store() {
        use storage_traits::indexeddb::{IndexKey, IndexUpdate, IndexedDBKeyType::Number};

        let mut db = indexed_db();
        let a = SqliteEngine::object_store_by_name(&db, "a").unwrap();
        let b = SqliteEngine::object_store_by_name(&db, "b").unwrap();
        let put = |db: &mut rusqlite::Connection, store, keys| {
            let updates = vec![IndexUpdate {
                name: "code".into(),
                keys,
            }];
            assert_eq!(
                SqliteEngine::put_item(db, store, Number(1.), vec![1], true, None, updates)
                    .unwrap(),
                PutItemResult::Key(Number(1.))
            );
        };
        let count = |db: &rusqlite::Connection| {
            db.query_row(
                "SELECT count(*) FROM unique_index_data WHERE value = ?",
                [encoding::serialize(&Number(1.))],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        put(&mut db, &a, vec![IndexKey::Generated]);
        put(&mut db, &b, vec![IndexKey::Generated]);
        assert_eq!(count(&db), 2);
        put(&mut db, &a, vec![]);
        assert_eq!(count(&db), 1);
        put(&mut db, &a, vec![IndexKey::Generated]);
        SqliteEngine::delete_item(&db, &a, IndexedDBKeyRange::only(Number(1.))).unwrap();
        assert_eq!(count(&db), 1);
        put(&mut db, &a, vec![IndexKey::Generated]);
        db.execute(
            "DELETE FROM object_store_index WHERE object_store_id = ? AND name = 'code'",
            [a.id],
        )
        .unwrap();
        assert_eq!(count(&db), 1);
        SqliteEngine::clear(&db, &b).unwrap();
        assert_eq!(count(&db), 0);
    }

    #[test]
    fn test_read_projections_respect_count_direction_and_record_order() {
        let mut connection = rusqlite::Connection::open_in_memory().unwrap();
        super::create::create_tables(&connection).unwrap();
        connection
            .execute(
                "INSERT INTO object_store (name) VALUES ('store'), ('other')",
                [],
            )
            .unwrap();
        let store = SqliteEngine::object_store_by_name(&connection, "store").unwrap();
        let other = SqliteEngine::object_store_by_name(&connection, "other").unwrap();
        let payload = |number: i32| postcard::to_stdvec(&vec![number as u8, 0x80]).unwrap();
        for number in [4, 1, 5, 2, 3] {
            SqliteEngine::put_item(
                &mut connection,
                &store,
                IndexedDBKeyType::Number(f64::from(number)),
                payload(number),
                false,
                None,
                vec![],
            )
            .unwrap();
        }
        SqliteEngine::put_item(
            &mut connection,
            &other,
            IndexedDBKeyType::Number(2.0),
            payload(99),
            false,
            None,
            vec![],
        )
        .unwrap();
        let range = || {
            IndexedDBKeyRange::new(
                Some(IndexedDBKeyType::Number(1.0)),
                Some(IndexedDBKeyType::Number(5.0)),
                true,
                true,
            )
        };
        for (count, reverse, expected) in [
            (None, false, vec![2, 3, 4]),
            (Some(0), false, vec![2, 3, 4]),
            (Some(2), false, vec![2, 3]),
            (Some(10), false, vec![2, 3, 4]),
            (None, true, vec![4, 3, 2]),
            (Some(0), true, vec![4, 3, 2]),
            (Some(2), true, vec![4, 3]),
            (Some(10), true, vec![4, 3, 2]),
        ] {
            let keys = SqliteEngine::get_all_keys(
                &connection,
                &store,
                range(),
                count,
                reverse,
            )
            .unwrap();
            assert_eq!(
                keys,
                expected
                    .iter()
                    .map(|&number| IndexedDBKeyType::Number(f64::from(number)))
                    .collect::<Vec<_>>(),
                "keys: count={count:?}, reverse={reverse}",
            );
            let values = SqliteEngine::get_all_items(
                &connection,
                &store,
                range(),
                count,
                reverse,
            )
            .unwrap();
            assert_eq!(
                values,
                expected.iter().map(|&number| payload(number)).collect::<Vec<_>>(),
                "values: count={count:?}, reverse={reverse}",
            );
            let records = SqliteEngine::get_all_records(
                &connection,
                &store,
                range(),
                count,
                reverse,
            )
            .unwrap();
            assert_eq!(
                records
                    .into_iter()
                    .map(|record| (record.key, record.primary_key, record.value))
                    .collect::<Vec<_>>(),
                expected
                    .iter()
                    .map(|&number| {
                        let key = IndexedDBKeyType::Number(f64::from(number));
                        (key.clone(), key, payload(number))
                    })
                    .collect::<Vec<_>>(),
                "records: count={count:?}, reverse={reverse}",
            );
        }
        assert_eq!(
            SqliteEngine::get_key(&connection, &store, range()).unwrap(),
            Some(encoding::serialize(&IndexedDBKeyType::Number(2.0))),
        );
        assert_eq!(
            SqliteEngine::get_item(&connection, &store, range()).unwrap(),
            Some(payload(2)),
        );
        for (reverse, offset, expected) in [
            (false, 0, Some(2)),
            (true, 0, Some(4)),
            (false, 2, Some(4)),
            (true, 2, Some(2)),
            (true, 3, None),
        ] {
            let row = SqliteEngine::cursor_record(&connection, &store, range(), reverse, false, offset)
                .unwrap();
            assert_eq!(row.map(|record| record.value), expected.map(payload));
        }
        let missing = || IndexedDBKeyRange::only(IndexedDBKeyType::Number(9.0));
        assert_eq!(
            SqliteEngine::get_key(&connection, &store, missing()).unwrap(),
            None,
        );
        assert_eq!(
            SqliteEngine::get_item(&connection, &store, missing()).unwrap(),
            None,
        );
        assert!(
            SqliteEngine::get_all_keys(&connection, &store, missing(), Some(0), true)
                .unwrap()
                .is_empty()
        );
        assert!(
            SqliteEngine::get_all_items(&connection, &store, missing(), Some(0), true)
                .unwrap()
                .is_empty()
        );
        assert!(
            SqliteEngine::get_all_records(&connection, &store, missing(), Some(0), true)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn test_key_projections_do_not_materialize_values() {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        super::create::create_tables(&connection).unwrap();
        connection
            .execute("INSERT INTO object_store (name) VALUES ('store')", [])
            .unwrap();
        let store = SqliteEngine::object_store_by_name(&connection, "store").unwrap();
        let key = encoding::serialize(&IndexedDBKeyType::Number(1.0));
        // A non-blob value makes an accidental Vec<u8> read fail in rusqlite.
        connection
            .execute(
                "INSERT INTO object_data (object_store_id, key, data) VALUES (?, ?, 'not a blob')",
                rusqlite::params![store.id, key],
            )
            .unwrap();
        assert_eq!(
            SqliteEngine::get_key(&connection, &store, IndexedDBKeyRange::default()).unwrap(),
            Some(key.clone()),
        );
        for (number, expected) in [(1.0, Some(key)), (2.0, None)] {
            let range = IndexedDBKeyRange::only(IndexedDBKeyType::Number(number));
            assert_eq!(
                SqliteEngine::get_key(&connection, &store, range).unwrap(),
                expected,
            );
        }

        assert_eq!(
            SqliteEngine::get_all_keys(
                &connection,
                &store,
                IndexedDBKeyRange::default(),
                Some(0),
                false,
            )
            .unwrap(),
            vec![IndexedDBKeyType::Number(1.0)],
        );
    }

    #[test]
    fn test_delete_item_range_respects_open_bounds() {
        fn remaining_keys_after_delete(
            lower: i32,
            upper: i32,
            lower_open: bool,
            upper_open: bool,
        ) -> Vec<i32> {
            let (_temp_dir, path, created, _proxy_map, _handle) = create_db("test_db".to_string());
            let thread_pool = get_pool();
            let mut db = SqliteEngine::new(
                path,
                created,
                &IndexedDBDescription {
                    name: "test_db".to_string(),
                    origin: test_origin(),
                },
                thread_pool,
            )
            .unwrap();
            let store_name = "test_store";
            db.create_store(store_name, None, false)
                .expect("Failed to create store");
            let store = SqliteEngine::object_store_by_name(&db.connection, store_name)
                .expect("Failed to get object store");

            for key in 1..=10 {
                SqliteEngine::put_item(
                    &mut db.connection,
                    &store,
                    IndexedDBKeyType::Number(key as f64),
                    vec![key as u8],
                    false,
                    None,
                    vec![],
                )
                .expect("Failed to seed object store");
            }

            SqliteEngine::delete_item(
                &db.connection,
                &store,
                IndexedDBKeyRange::new(
                    Some(IndexedDBKeyType::Number(lower as f64)),
                    Some(IndexedDBKeyType::Number(upper as f64)),
                    lower_open,
                    upper_open,
                ),
            )
            .expect("Failed to delete key range");

            SqliteEngine::get_all_keys(&db.connection, &store, IndexedDBKeyRange::default(), None, false)
                .expect("Failed to read remaining keys")
                .into_iter()
                .map(|key| match key {
                    IndexedDBKeyType::Number(number) => number as i32,
                    other => panic!("Expected numeric key, got {other:?}"),
                })
                .collect()
        }

        assert_eq!(
            remaining_keys_after_delete(3, 8, false, false),
            vec![1, 2, 9, 10]
        );
        assert_eq!(
            remaining_keys_after_delete(3, 8, true, false),
            vec![1, 2, 3, 9, 10]
        );
        assert_eq!(
            remaining_keys_after_delete(3, 8, false, true),
            vec![1, 2, 8, 9, 10]
        );
        assert_eq!(
            remaining_keys_after_delete(3, 8, true, true),
            vec![1, 2, 3, 8, 9, 10]
        );
    }
}
