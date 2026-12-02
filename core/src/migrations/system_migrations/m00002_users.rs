use crate::utils::sql;
use futures::FutureExt;
use sea_query::Expr;
use sqlx::{PgConnection, Postgres};
use sqlx_migrator::error::Error;
use sqlx_migrator::migration::Migration;
use sqlx_migrator::operation::Operation;

use crate::migrations::generate_app_state_for_migrations;
use crate::services::collections::schema::SchemaService;
use crate::services::collections::schema::TableBuilderExt;
use crate::services::context::AppContext;
pub(crate) struct M0002Operation {
    pub(crate) app_context: AppContext,
}

#[async_trait::async_trait]
impl Operation<Postgres> for M0002Operation {
    async fn up(&self, _: &mut PgConnection) -> Result<(), Error> {
        let state = generate_app_state_for_migrations().await;
        state
            .db_new_transaction(|tx| {
                let state = state.clone();
                let app_context = self.app_context.clone();
                async move {
                    let table_service = SchemaService::new(&state, &app_context);

                    table_service
                        .create_table(
                            "alcedocore_users",
                            |builder| {
                                builder.add_col("id", |mut c| {
                                    c.not_null().uuid().primary_key().clone()
                                });
                                builder.add_col("email", |mut c| c.not_null().string().clone());
                                builder
                                    .add_col("password_hash", |mut c| c.not_null().text().clone());
                                builder.add_col("is_admin", |mut c| {
                                    c.boolean().default(false).clone()
                                });
                                builder.add_col("last_login", |mut c| c.timestamp().clone());
                                builder.add_col("created_at", |mut c| {
                                    c.date_time().default(Expr::current_timestamp()).clone()
                                });
                                builder.add_col("updated_at", |mut c| {
                                    c.date_time().default(Expr::current_timestamp()).clone()
                                });
                            },
                            None,
                            &mut Some(tx),
                        )
                        .await?;

                    Ok(())
                }
                .boxed()
            })
            .await
            .map_err(|e| Error::Box(Box::new(e)))?;
        Ok(())
    }

    async fn down(&self, connection: &mut PgConnection) -> Result<(), Error> {
        sql::query("DROP TABLE IF EXISTS alcedocore_users CASCADE;")
            .execute(connection)
            .await
            .unwrap();
        Ok(())
    }
}

pub(crate) struct M0002Migration {
    pub(crate) app_context: AppContext,
}

impl Migration<Postgres> for M0002Migration {
    fn app(&self) -> &'static str {
        "main"
    }

    fn name(&self) -> &'static str {
        "m0002_users"
    }

    fn parents(&self) -> Vec<Box<dyn Migration<Postgres>>> {
        vec![Box::new(super::m00001_init::M0001Migration {
            app_context: self.app_context.clone(),
        })]
    }

    fn operations(&self) -> Vec<Box<dyn Operation<Postgres>>> {
        vec![Box::new(M0002Operation {
            app_context: self.app_context.clone(),
        })]
    }
}
