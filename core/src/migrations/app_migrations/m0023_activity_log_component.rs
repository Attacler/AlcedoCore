use crate::utils::sql;
use sqlx::{PgConnection, Postgres};
use sqlx_migrator::error::Error;
use sqlx_migrator::migration::Migration;
use sqlx_migrator::operation::Operation;

use crate::services::collections::ddl::quote;
use crate::services::context::AppContext;

/// Adds `component` to the per-app-version system and collection logs: which
/// component performed the action — `core`, or `plugin:<slug>` when a plugin
/// acted (via its SDK callback identity). Complements `actor_id` (the user).
pub(crate) struct M0023Operation {
    app_context: AppContext,
}

#[async_trait::async_trait]
impl Operation<Postgres> for M0023Operation {
    async fn up(&self, connection: &mut PgConnection) -> Result<(), Error> {
        let schema = quote(&self.app_context.schema_name());
        for table in ["alcedocore_system_logs", "alcedocore_collection_logs"] {
            sql::query(&format!(
                r#"ALTER TABLE {schema}."{table}" ADD COLUMN IF NOT EXISTS "component" text NOT NULL DEFAULT 'core';"#
            ))
            .execute(&mut *connection)
            .await?;
        }
        Ok(())
    }

    async fn down(&self, connection: &mut PgConnection) -> Result<(), Error> {
        let schema = quote(&self.app_context.schema_name());
        for table in ["alcedocore_system_logs", "alcedocore_collection_logs"] {
            sql::query(&format!(
                r#"ALTER TABLE {schema}."{table}" DROP COLUMN IF EXISTS "component";"#
            ))
            .execute(&mut *connection)
            .await?;
        }
        Ok(())
    }
}

pub(crate) struct M0023Migration {
    pub(crate) app_context: AppContext,
}

impl Migration<Postgres> for M0023Migration {
    fn app(&self) -> &'static str {
        "main"
    }

    fn name(&self) -> &'static str {
        "m0023_activity_log_component"
    }

    fn parents(&self) -> Vec<Box<dyn Migration<Postgres>>> {
        vec![Box::new(super::m0022_fields_collection_api_key::M0022Migration {
            app_context: self.app_context.clone(),
        })]
    }

    fn operations(&self) -> Vec<Box<dyn Operation<Postgres>>> {
        vec![Box::new(M0023Operation {
            app_context: self.app_context.clone(),
        })]
    }
}
