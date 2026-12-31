//! sqlx 0.9 requires every dynamic SQL string to be explicitly audited
//! (`SqlSafeStr`); plain `&str`/`String` no longer compile. The core builds
//! SQL from internal catalog identifiers (schema/table/column names), never
//! raw user input — values always go through bind parameters — so the audit
//! happens once here instead of wrapping every call site in `AssertSqlSafe`.

use sqlx::Database;
use sqlx::query::{Query, QueryAs, QueryScalar};
use sqlx::FromRow;

#[inline]
pub fn query<DB: Database>(sql: &str) -> Query<'static, DB, DB::Arguments> {
    sqlx::query(sqlx::AssertSqlSafe(sql))
}

#[inline]
pub fn query_as<DB, O>(sql: &str) -> QueryAs<'static, DB, O, DB::Arguments>
where
    DB: Database,
    O: for<'r> FromRow<'r, DB::Row>,
{
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
}

#[inline]
pub fn query_scalar<DB, O>(sql: &str) -> QueryScalar<'static, DB, O, DB::Arguments>
where
    DB: Database,
    (O,): for<'r> FromRow<'r, DB::Row>,
{
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
}
