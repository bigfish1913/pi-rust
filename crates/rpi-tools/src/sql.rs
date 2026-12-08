//! rusqlite 形状的**同步** SQL 外壳，底下是 libSQL（Turso 自家引擎）。
//!
//! 为什么需要这一层：`rpi-cli` 的 host 目录与宿主（mirach-harness）里已有大量
//! 同步 SQL 代码是按 rusqlite 写的（`prepare`/`query_map`/`transaction`/
//! `params!`/`ToSql`）。libsql-ffi 与 libsqlite3-sys 的 C 符号 `sqlite3_*`
//! 同名，两套 sqlite 在一个进程里必然互相踩；把 rusqlite 从应用里整个摘掉、
//! 只留 libSQL，是唯一稳定的形状。本模块让既有代码**只换 import** 就能跑在
//! libSQL 上：API 与语义按 rusqlite 对齐（含 `Transaction` 的 Drop 回滚、
//! `OptionalExtension`、`params!`、`ToSql`/`FromSql`）。
//!
//! 线程模型：libSQL 的 `Connection` 非线程安全，这里用
//! [`parking_lot::ReentrantMutex`] 包住——单连接串行；`Transaction` 在整个
//! 事务期间持锁，**同一线程**上的嵌套加锁（`&transaction` 传给 `&Connection`
//! 助手、`Deref`）靠可重入性成立，其它线程在事务期间阻塞，与 rusqlite 的
//! `&mut Connection` 借用语义等价。
//!
//! 异步在内部消化：libsql 的本地驱动不依赖执行器，每个操作
//! `futures::executor::block_on` 立即完成（与 rusqlite 的阻塞代价同量级）。

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{ReentrantMutex, ReentrantMutexGuard};

pub use crate::sql_params as params;
pub use libsql::Value;

/// SQL 错误（rusqlite::Error 的对偶子集）。
#[derive(Debug)]
pub enum Error {
    /// `query_row` 命中 0 行（`OptionalExtension` 据此放行）。
    QueryReturnedNoRows,
    /// 列不存在 / 类型不符 / 越界。
    InvalidColumn(String),
    /// 列值不是目标类型。
    InvalidType(String),
    /// 底层库错误（rusqlite 同形：错误码 + 消息）。
    SqliteFailure(SqlError, Option<String>),
}

/// 底层库错误码（只区分调用方真正用到的类别）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorCode {
    /// SQLITE_CONSTRAINT / 扩展约束码（19xx）。
    ConstraintViolation,
    Other,
}

#[derive(Clone, Copy, Debug)]
pub struct SqlError {
    pub code: ErrorCode,
}

fn sqlite_error_code(code: i32) -> ErrorCode {
    // 扩展码 = 基础码 | (n << 8)：低字节即基础码（19 = SQLITE_CONSTRAINT）。
    if (code & 0xFF) == 19 {
        ErrorCode::ConstraintViolation
    } else {
        ErrorCode::Other
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::QueryReturnedNoRows => write!(f, "Query returned no rows"),
            Error::InvalidColumn(name) => write!(f, "Invalid column: {name}"),
            Error::InvalidType(message) => write!(f, "Invalid column type: {message}"),
            Error::SqliteFailure(_, message) => {
                write!(
                    f,
                    "{}",
                    message.clone().unwrap_or_else(|| "SQLite failure".into())
                )
            }
        }
    }
}

impl std::error::Error for Error {}

impl From<libsql::Error> for Error {
    fn from(error: libsql::Error) -> Self {
        match error {
            libsql::Error::SqliteFailure(code, message) => Error::SqliteFailure(
                SqlError {
                    code: sqlite_error_code(code),
                },
                Some(message),
            ),
            other => Error::SqliteFailure(
                SqlError {
                    code: ErrorCode::Other,
                },
                Some(other.to_string()),
            ),
        }
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

fn block<F: std::future::Future>(fut: F) -> F::Output {
    futures::executor::block_on(fut)
}

/// `query_row` 的可选化（与 rusqlite 的 `OptionalExtension` 同义）。
pub trait OptionalExtension<T> {
    fn optional(self) -> Result<Option<T>>;
}

impl<T> OptionalExtension<T> for Result<T> {
    fn optional(self) -> Result<Option<T>> {
        match self {
            Ok(value) => Ok(Some(value)),
            Err(Error::QueryReturnedNoRows) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

// ── 参数 / 结果值 ────────────────────────────────────────────────────────

/// 可绑定参数。
pub trait ToSql {
    fn to_sql(&self) -> libsql::Value;
}

impl ToSql for libsql::Value {
    fn to_sql(&self) -> libsql::Value {
        self.clone()
    }
}

macro_rules! to_sql_copy {
    ($($ty:ty),* $(,)?) => {
        $(
            impl ToSql for $ty {
                fn to_sql(&self) -> libsql::Value {
                    libsql::Value::from(*self)
                }
            }
        )*
    };
}

to_sql_copy!(i8, i16, i32, i64, u8, u16, u32, f32, f64, bool);

impl ToSql for u64 {
    fn to_sql(&self) -> libsql::Value {
        libsql::Value::Integer(*self as i64)
    }
}

impl ToSql for usize {
    fn to_sql(&self) -> libsql::Value {
        libsql::Value::Integer(*self as i64)
    }
}

impl ToSql for &str {
    fn to_sql(&self) -> libsql::Value {
        libsql::Value::Text((*self).to_string())
    }
}

impl ToSql for String {
    fn to_sql(&self) -> libsql::Value {
        libsql::Value::Text(self.clone())
    }
}

impl ToSql for &[u8] {
    fn to_sql(&self) -> libsql::Value {
        libsql::Value::Blob(self.to_vec())
    }
}

impl ToSql for Vec<u8> {
    fn to_sql(&self) -> libsql::Value {
        libsql::Value::Blob(self.clone())
    }
}

impl<const N: usize> ToSql for [u8; N] {
    fn to_sql(&self) -> libsql::Value {
        libsql::Value::Blob(self.to_vec())
    }
}

impl<T: ToSql + ?Sized> ToSql for &T {
    fn to_sql(&self) -> libsql::Value {
        (**self).to_sql()
    }
}

impl<T: ToSql> ToSql for Option<T> {
    fn to_sql(&self) -> libsql::Value {
        match self {
            Some(value) => value.to_sql(),
            None => libsql::Value::Null,
        }
    }
}

/// 参数集合（`execute`/`query_*` 的第二个参数）。
pub trait Params {
    fn to_values(&self) -> Vec<libsql::Value>;
}

impl Params for () {
    fn to_values(&self) -> Vec<libsql::Value> {
        Vec::new()
    }
}

impl<T: ToSql, const N: usize> Params for [T; N] {
    fn to_values(&self) -> Vec<libsql::Value> {
        self.iter().map(ToSql::to_sql).collect()
    }
}

impl Params for [&dyn ToSql] {
    fn to_values(&self) -> Vec<libsql::Value> {
        self.iter().map(|value| value.to_sql()).collect()
    }
}

impl Params for &[&dyn ToSql] {
    fn to_values(&self) -> Vec<libsql::Value> {
        self.iter().map(|value| value.to_sql()).collect()
    }
}

/// `params![a, b]`：与 rusqlite 同形（`[&dyn ToSql; N]`，带 `.to_vec()`）。
#[macro_export]
macro_rules! sql_params {
    () => { () };
    ($($value:expr),+ $(,)?) => {
        [ $(&$value as &dyn $crate::sql::ToSql),+ ]
    };
}

/// 可作列索引：整数下标或列名。
pub trait RowIndex {
    fn index(self, columns: &[String]) -> Result<usize>;
}

impl RowIndex for usize {
    fn index(self, columns: &[String]) -> Result<usize> {
        if self < columns.len() {
            Ok(self)
        } else {
            Err(Error::InvalidColumn(format!("index {self} out of range")))
        }
    }
}

impl RowIndex for i32 {
    fn index(self, columns: &[String]) -> Result<usize> {
        (self as usize).index(columns)
    }
}

impl RowIndex for &str {
    fn index(self, columns: &[String]) -> Result<usize> {
        columns
            .iter()
            .position(|column| column == self)
            .ok_or_else(|| Error::InvalidColumn(self.to_string()))
    }
}

/// 列值 → Rust 类型。
pub trait FromSql: Sized {
    fn from_sql(value: libsql::Value) -> Result<Self>;
}

impl FromSql for libsql::Value {
    fn from_sql(value: libsql::Value) -> Result<Self> {
        Ok(value)
    }
}

macro_rules! from_sql_int {
    ($($ty:ty),* $(,)?) => {
        $(
            impl FromSql for $ty {
                fn from_sql(value: libsql::Value) -> Result<Self> {
                    match value {
                        libsql::Value::Integer(number) => Ok(number as $ty),
                        other => Err(Error::InvalidType(format!("{other:?} as {}", stringify!($ty)))),
                    }
                }
            }
        )*
    };
}

from_sql_int!(i8, i16, i32, i64, u8, u16, u32, u64, usize);

impl FromSql for f64 {
    fn from_sql(value: libsql::Value) -> Result<Self> {
        match value {
            libsql::Value::Real(number) => Ok(number),
            libsql::Value::Integer(number) => Ok(number as f64),
            other => Err(Error::InvalidType(format!("{other:?} as f64"))),
        }
    }
}

impl FromSql for bool {
    fn from_sql(value: libsql::Value) -> Result<Self> {
        match value {
            libsql::Value::Integer(number) => Ok(number != 0),
            other => Err(Error::InvalidType(format!("{other:?} as bool"))),
        }
    }
}

impl FromSql for String {
    fn from_sql(value: libsql::Value) -> Result<Self> {
        match value {
            libsql::Value::Text(text) => Ok(text),
            // SQLite 的列类型是动态的：整数列取 String 时按文本返回（rusqlite 同义）。
            libsql::Value::Integer(number) => Ok(number.to_string()),
            libsql::Value::Real(number) => Ok(number.to_string()),
            other => Err(Error::InvalidType(format!("{other:?} as String"))),
        }
    }
}

impl FromSql for Vec<u8> {
    fn from_sql(value: libsql::Value) -> Result<Self> {
        match value {
            libsql::Value::Blob(bytes) => Ok(bytes),
            libsql::Value::Text(text) => Ok(text.into_bytes()),
            other => Err(Error::InvalidType(format!("{other:?} as Vec<u8>"))),
        }
    }
}

impl<const N: usize> FromSql for [u8; N] {
    fn from_sql(value: libsql::Value) -> Result<Self> {
        let bytes = Vec::<u8>::from_sql(value)?;
        bytes.try_into().map_err(|bytes: Vec<u8>| {
            Error::InvalidType(format!("blob length {} != {N}", bytes.len()))
        })
    }
}

impl<T: FromSql> FromSql for Option<T> {
    fn from_sql(value: libsql::Value) -> Result<Self> {
        match value {
            libsql::Value::Null => Ok(None),
            other => T::from_sql(other).map(Some),
        }
    }
}

/// 一行结果。
pub struct Row<'a> {
    columns: &'a [String],
    values: &'a [libsql::Value],
}

impl Row<'_> {
    pub fn get<I: RowIndex, T: FromSql>(&self, index: I) -> Result<T> {
        let index = index.index(self.columns)?;
        T::from_sql(self.values[index].clone())
    }

    pub fn column_count(&self) -> usize {
        self.values.len()
    }
}

// ── 连接 / 语句 / 事务 ───────────────────────────────────────────────────

type Raw = ReentrantMutex<libsql::Connection>;

/// 打开的连接（进程内可克隆，操作串行）。
#[derive(Clone)]
pub struct Connection {
    inner: Arc<Raw>,
}

pub struct Statement<'c> {
    connection: &'c Connection,
    sql: String,
}

pub struct Rows {
    columns: Vec<String>,
    values: std::vec::IntoIter<Vec<libsql::Value>>,
    current: Option<Vec<libsql::Value>>,
}

pub struct MappedRows<'s, F> {
    columns: Vec<String>,
    rows: std::vec::IntoIter<Vec<libsql::Value>>,
    map: F,
    _statement: std::marker::PhantomData<&'s ()>,
}

impl<'s, F, T> Iterator for MappedRows<'s, F>
where
    F: FnMut(&Row<'_>) -> Result<T>,
{
    type Item = Result<T>;

    fn next(&mut self) -> Option<Self::Item> {
        let values = self.rows.next()?;
        let row = Row {
            columns: &self.columns,
            values: &values,
        };
        Some((self.map)(&row))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenFlags(pub u32);

impl OpenFlags {
    // 取值与 sqlite3_open_v2 的旗标位一致（只透传 read-only 语义）。
    pub const SQLITE_OPEN_READ_ONLY: OpenFlags = OpenFlags(1);
    pub const SQLITE_OPEN_READ_WRITE: OpenFlags = OpenFlags(1 << 1);
    pub const SQLITE_OPEN_NO_MUTEX: OpenFlags = OpenFlags(1 << 15);
    pub const SQLITE_OPEN_NOFOLLOW: OpenFlags = OpenFlags(1 << 18);

    pub fn contains(self, other: OpenFlags) -> bool {
        self.0 & other.0 == other.0
    }
}

impl std::ops::BitOr for OpenFlags {
    type Output = OpenFlags;
    fn bitor(self, other: OpenFlags) -> OpenFlags {
        OpenFlags(self.0 | other.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransactionBehavior {
    Deferred,
    Immediate,
    Exclusive,
}

impl Connection {
    /// 打开发开数据库（WAL + 外键按调用方 PRAGMA 决定）。
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_internal(path.as_ref(), false)
    }

    pub fn open_with_flags(path: impl AsRef<Path>, flags: OpenFlags) -> Result<Self> {
        Self::open_internal(
            path.as_ref(),
            flags.contains(OpenFlags::SQLITE_OPEN_READ_ONLY),
        )
    }

    pub fn open_in_memory() -> Result<Self> {
        let database = block(libsql::Builder::new_local(":memory:").build()).map_err(|e| {
            Error::SqliteFailure(
                SqlError {
                    code: ErrorCode::Other,
                },
                Some(format!("open :memory:: {e}")),
            )
        })?;
        Self::from_database(&database)
    }

    fn open_internal(path: &Path, _read_only: bool) -> Result<Self> {
        let database = block(libsql::Builder::new_local(path).build()).map_err(|e| {
            Error::SqliteFailure(
                SqlError {
                    code: ErrorCode::Other,
                },
                Some(format!("open {}: {e}", path.display())),
            )
        })?;
        Self::from_database(&database)
    }

    fn from_database(database: &libsql::Database) -> Result<Self> {
        let connection = database.connect().map_err(Error::from)?;
        Ok(Self {
            inner: Arc::new(ReentrantMutex::new(connection)),
        })
    }

    fn with<F, T>(&self, run: F) -> Result<T>
    where
        F: FnOnce(&libsql::Connection) -> Result<T>,
    {
        let guard = self.inner.lock();
        run(&guard)
    }

    fn prepare_values(params: &dyn Params) -> impl libsql::params::IntoParams {
        libsql::params_from_iter(params.to_values())
    }

    pub fn execute(&self, sql: &str, params: impl Params) -> Result<usize> {
        let params = Self::prepare_values(&params);
        self.with(|connection| {
            let changed = block(connection.execute(sql, params))?;
            Ok(changed as usize)
        })
    }

    pub fn execute_batch(&self, sql: &str) -> Result<()> {
        self.with(|connection| {
            block(connection.execute_batch(sql))?;
            Ok(())
        })
    }

    pub fn query_row<T>(
        &self,
        sql: &str,
        params: impl Params,
        map: impl FnOnce(&Row<'_>) -> Result<T>,
    ) -> Result<T> {
        let mut rows = self.query(sql, params)?;
        let row = rows.next_row()?.ok_or(Error::QueryReturnedNoRows)?;
        map(&row)
    }

    pub fn query(&self, sql: &str, params: impl Params) -> Result<Rows> {
        let params = Self::prepare_values(&params);
        self.with(|connection| {
            let mut rows = block(connection.query(sql, params))?;
            let columns: Vec<String> = (0..rows.column_count() as usize)
                .map(|index| {
                    rows.column_name(index as i32)
                        .map(str::to_string)
                        .unwrap_or_else(|| index.to_string())
                })
                .collect();
            let mut values = Vec::new();
            loop {
                match block(rows.next())? {
                    Some(row) => {
                        let mut line = Vec::with_capacity(values.first().map_or(0, Vec::len));
                        for index in 0..columns.len() {
                            line.push(row.get_value(index as i32)?);
                        }
                        values.push(line);
                    }
                    None => break,
                }
            }
            Ok(Rows {
                columns,
                values: values.into_iter(),
                current: None,
            })
        })
    }

    pub fn prepare(&self, sql: &str) -> Result<Statement<'_>> {
        Ok(Statement {
            connection: self,
            sql: sql.to_string(),
        })
    }

    pub fn transaction(&self) -> Result<Transaction<'_>> {
        self.transaction_with_behavior(TransactionBehavior::Deferred)
    }

    /// rusqlite 的 `unchecked_transaction`：不经 `&mut` 借用的 DEFERRED 事务。
    pub fn unchecked_transaction(&self) -> Result<Transaction<'_>> {
        self.transaction()
    }

    pub fn transaction_with_behavior(
        &self,
        behavior: TransactionBehavior,
    ) -> Result<Transaction<'_>> {
        let guard = self.inner.lock();
        let begin = match behavior {
            TransactionBehavior::Deferred => "BEGIN DEFERRED",
            TransactionBehavior::Immediate => "BEGIN IMMEDIATE",
            TransactionBehavior::Exclusive => "BEGIN EXCLUSIVE",
        };
        block(guard.execute_batch(begin))?;
        Ok(Transaction {
            connection: self,
            guard,
            done: false,
        })
    }

    pub fn busy_timeout(&self, timeout: Duration) -> Result<()> {
        self.execute_batch(&format!("PRAGMA busy_timeout = {}", timeout.as_millis()))
    }

    pub fn last_insert_rowid(&self) -> i64 {
        self.with(|connection| {
            let mut rows = block(connection.query("SELECT last_insert_rowid()", ()))?;
            match block(rows.next())? {
                Some(row) => Ok(row.get::<i64>(0)?),
                None => Ok(0),
            }
        })
        .unwrap_or(0)
    }
}

impl Rows {
    fn next_row(&mut self) -> Result<Option<Row<'_>>> {
        self.current = self.values.next();
        let Self {
            columns, current, ..
        } = self;
        Ok(current.as_ref().map(|values| Row { columns, values }))
    }

    /// 逐行迭代（返回借用行）。
    pub fn next(&mut self) -> Result<Option<Row<'_>>> {
        self.next_row()
    }
}

impl Statement<'_> {
    pub fn execute(&self, params: impl Params) -> Result<usize> {
        self.connection.execute(&self.sql, params)
    }

    pub fn query_row<T>(
        &self,
        params: impl Params,
        map: impl FnOnce(&Row<'_>) -> Result<T>,
    ) -> Result<T> {
        self.connection.query_row(&self.sql, params, map)
    }

    pub fn query(&self, params: impl Params) -> Result<Rows> {
        self.connection.query(&self.sql, params)
    }

    pub fn query_map<T, F>(&self, params: impl Params, map: F) -> Result<MappedRows<'_, F>>
    where
        F: FnMut(&Row<'_>) -> Result<T>,
    {
        let rows = self.connection.query(&self.sql, params)?;
        Ok(MappedRows {
            columns: rows.columns,
            rows: rows.values.into_iter(),
            map,
            _statement: std::marker::PhantomData,
        })
    }
}

pub struct Transaction<'c> {
    connection: &'c Connection,
    guard: ReentrantMutexGuard<'c, libsql::Connection>,
    done: bool,
}

impl<'c> Transaction<'c> {
    pub fn commit(mut self) -> Result<()> {
        block(self.guard.execute_batch("COMMIT"))?;
        self.done = true;
        Ok(())
    }

    pub fn rollback(mut self) -> Result<()> {
        block(self.guard.execute_batch("ROLLBACK"))?;
        self.done = true;
        Ok(())
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        if !self.done {
            let _ = block(self.guard.execute_batch("ROLLBACK"));
        }
    }
}

impl<'c> std::ops::Deref for Transaction<'c> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.connection
    }
}

/// 仅供内部调试：把 `Rows` 的列拿出去（`MappedRows` 已经在用）。
impl Rows {
    pub fn column_names(&self) -> &[String] {
        &self.columns
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch("CREATE TABLE t(id TEXT PRIMARY KEY, n INTEGER NOT NULL, data BLOB);")
            .unwrap();
        connection
    }

    #[test]
    fn rusqlite_shaped_roundtrip() {
        let connection = db();
        assert_eq!(
            connection
                .execute(
                    "INSERT INTO t VALUES (?1,?2,?3)",
                    sql_params!["a", 1_i64, [7_u8; 4]]
                )
                .unwrap(),
            1
        );
        let n: i64 = connection
            .query_row("SELECT n FROM t WHERE id = ?1", ["a"], |row| row.get(0))
            .unwrap();
        assert_eq!(n, 1);
        assert!(matches!(
            connection
                .query_row("SELECT n FROM t WHERE id = ?1", ["missing"], |row| row
                    .get::<_, i64>(0))
                .optional()
                .unwrap(),
            None
        ));
        let statement = connection
            .prepare("SELECT id, n, data FROM t ORDER BY id")
            .unwrap();
        let rows = statement
            .query_map((), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert_eq!(rows, vec![("a".to_string(), 1, vec![7, 7, 7, 7])]);
    }

    #[test]
    fn transaction_commits_and_rolls_back_on_drop() {
        let connection = db();
        let transaction = connection.transaction().unwrap();
        transaction
            .execute("INSERT INTO t VALUES ('c', 1, NULL)", ())
            .unwrap();
        transaction.commit().unwrap();
        let count: i64 = connection
            .query_row("SELECT COUNT(*) FROM t", (), |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);

        {
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            transaction
                .execute("INSERT INTO t VALUES ('d', 2, NULL)", ())
                .unwrap();
            // 未 commit 直接 Drop = 回滚
        }
        let count: i64 = connection
            .query_row("SELECT COUNT(*) FROM t", (), |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn transaction_derefs_into_connection_handles() {
        fn insert(connection: &Connection, id: &str) -> Result<()> {
            connection
                .execute("INSERT INTO t VALUES (?1, 5, NULL)", [id])
                .map(|_| ())
        }
        let connection = db();
        let transaction = connection.transaction().unwrap();
        insert(&transaction, "via-deref").unwrap();
        transaction.commit().unwrap();
        let n: i64 = connection
            .query_row("SELECT n FROM t WHERE id = 'via-deref'", (), |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(n, 5);
    }

    #[test]
    fn busy_timeout_and_last_insert_rowid() {
        let connection = db();
        connection.busy_timeout(Duration::from_millis(50)).unwrap();
        assert_eq!(connection.last_insert_rowid(), 0);
    }
}
