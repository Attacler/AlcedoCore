use crate::utils::sql;
use sqlx::{PgConnection, Postgres};
use sqlx_migrator::error::Error;
use sqlx_migrator::migration::Migration;
use sqlx_migrator::operation::Operation;

/// Adds `component` to the global system log: which component performed the
/// action — `core`, or `plugin:<slug>` when a plugin acted (via its SDK
/// callback identity). Complements `actor_id` (the user, when any).
pub(crate) struct M0020Operation;

#[async_trait::async_trait]
impl Operation<Postgres> for M0020Operation {
    async fn up(&self, connection: &mut PgConnection) -> Result<(), Error> {
        sql::query(
            "ALTER TABLE alcedocore.alcedocore_system_logs \
             ADD COLUMN IF NOT EXISTS \"component\" text NOT NULL DEFAULT 'core';",
        )
        .execute(&mut *connection)
        .await?;
        Ok(())
    }

    async fn down(&self, connection: &mut PgConnection) -> Result<(), Error> {
        sql::query(
            "ALTER TABLE alcedocore.alcedocore_system_logs DROP COLUMN IF EXISTS \"component\";",
        )
        .execute(&mut *connection)
        .await?;
        Ok(())
    }
}

pub(crate) struct M0020Migration;

impl Migration<Postgres> for M0020Migration {
    fn app(&self) -> &'static str {
        "main"
    }

    fn name(&self) -> &'static str {
        "m0020_activity_log_component"
    }

    fn parents(&self) -> Vec<Box<dyn Migration<Postgres>>> {
        vec![Box::new(super::m00019_version_name_unique::M0019Migration)]
    }

    fn operations(&self) -> Vec<Box<dyn Operation<Postgres>>> {
        vec![Box::new(M0020Operation)]
    }
}
