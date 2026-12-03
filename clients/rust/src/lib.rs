//! Execute graph queries through a caller-owned connection and registered schema.
pub use arrow;
pub use arrow::record_batch::{RecordBatch, RecordBatchReader};
/// SQL work is an engine-adapter contract, never a customer compilation result.
pub use orchiddb::compiler::CompiledSql as SqlWork;
pub use orchiddb::compiler::{Authorization, PermissionRelation, PermissionScope};
pub use orchiddb::execution::{SqlDialect, SqlSession};
pub use orchiddb::execution::postgres_graph::{GraphError as PostgresGraphError, GraphRows, PostgresGraph};
pub use orchiddb::execution::postgres_mapped::MappedPostgresGraph;
pub use orchiddb::session::{Query, Schema};
pub use orchiddb::streaming;
#[cfg(feature = "opa")]
pub use orchiddb::opa;
pub use orchiddb::catalog::{Catalog, CatalogAuth, Credential, InMemoryCatalog, CatalogSnapshot, CatalogGraph, CatalogPublish, CatalogGrants, CatalogRecord, CatalogManifest, CatalogPrincipal, ResolvedCatalog, RelationshipDeclaration, CypherRelationship, RelationshipParameter, RelationshipReturns};
#[cfg(feature = "orchid-catalog")]
pub use orchiddb::catalog::OrchidCatalog;
use std::sync::Arc;
mod statistics;

#[derive(Debug, thiserror::Error)]
pub enum Error<E> {
    #[error("graph query: {0}")]
    Query(String),
    #[error(transparent)]
    Execution(orchiddb::execution::ExecutionError<E>),
}

/// Borrows or owns the supplied adapter; graph schema is retained on this connection.
pub struct Connection<S> {
    session: S,
    catalog: Arc<dyn Catalog>,
    #[cfg(feature = "opa")]
    opa: Option<opa::Policy>,
    statistics: statistics::Statistics,
}
impl<S: SqlSession> Connection<S> {
    pub fn new(session: S, schema: Schema) -> Self {
        Self {
            session,
            catalog: Arc::new(InMemoryCatalog::new(schema)),
            statistics: Default::default(),
            #[cfg(feature = "opa")]
            opa: None,
        }
    }
    pub fn with_catalog(session: S, catalog: Arc<dyn Catalog>) -> Self {
        Self { session, catalog, statistics: Default::default(), #[cfg(feature = "opa")] opa: None }
    }
    /// Use this connection's session and registered schema for Lean Cypher reads and writes.
    pub async fn into_mapped_postgres_graph(
        self,
        lean: impl AsRef<std::path::Path>,
    ) -> Result<MappedPostgresGraph<S>, PostgresGraphError<S::Error>> {
        #[cfg(feature = "opa")]
        if self.opa.is_some() {
            return Err(PostgresGraphError::Graph(
                "mapped PostgreSQL writes use database authorization and cannot inherit OPA policies".into(),
            ));
        }
        let snapshot = self.catalog.snapshot().await.map_err(PostgresGraphError::Graph)?;
        MappedPostgresGraph::new(self.session, lean, snapshot.schema).await
    }
    /// Bind a host-authenticated identity and policy to every query on this connection.
    #[cfg(feature = "opa")]
    pub fn with_opa(mut self, policy: opa::Policy) -> Self {
        self.opa = Some(policy);
        self
    }
    pub async fn query(&mut self, query: Query) -> Result<S::Output<'_>, Error<S::Error>> {
        let snapshot = self.catalog.snapshot().await.map_err(Error::Query)?;
        let request = snapshot.schema.resolve().await.map_err(Error::Query)?.request(self.session.dialect().name(), &query)
            .map_err(Error::Query)?;
        #[cfg(feature = "opa")]
        let request = { let mut request = request; request.opa = self.opa.clone(); request };
        let work = self
            .statistics
            .compile_typed(request)
            .await
            .map_err(Error::Query)?;
        orchiddb::execution::execute(&mut self.session, &work)
            .await
            .map_err(Error::Execution)
    }
    pub async fn generate_statistics<C: statistics::StatisticsCollector>(
        &mut self,
        collector: C,
    ) -> Result<serde_json::Value, String> {
        #[cfg(feature = "opa")]
        if self.opa.is_some() {
            return Err("statistics collection requires a separate administrative connection".into());
        }
        let snapshot = self.catalog.snapshot().await?;
        let request = snapshot.schema.resolve().await?.request(self.session.dialect().name(), &Query::cypher("RETURN 1"))?;
        self.statistics
            .generate(
                serde_json::to_value(request).map_err(|e| e.to_string())?,
                collector,
            )
            .await?;
        Ok(self.statistics.report().cloned().unwrap_or_default())
    }
    pub fn save_statistics(&self, path: impl AsRef<std::path::Path>) -> Result<(), String> {
        self.statistics.save(path)
    }
    pub async fn load_statistics(
        &mut self,
        path: impl AsRef<std::path::Path>,
    ) -> Result<(), String> {
        self.statistics.load(path).await
    }
    pub async fn clear_statistics(&mut self) -> Result<(), String> {
        self.statistics.clear().await
    }
    pub fn into_session(self) -> S {
        self.session
    }
}
pub use statistics::StatisticsCollector;

/// Engine adapter for federated execution. The connection owns query routing.
pub use orchiddb::federation::Session as EngineSession;
pub struct FederatedConnection {
    catalog: Arc<dyn Catalog>,
    #[cfg(feature = "opa")]
    opa: Option<opa::Policy>,
    target: String,
    dialect: String,
    sessions: std::collections::BTreeMap<String, Box<dyn EngineSession>>,
}
impl FederatedConnection {
    pub fn new(
        schema: Schema,
        target: &str,
        sessions: std::collections::BTreeMap<String, Box<dyn EngineSession>>,
    ) -> Result<Self, String> {
        Self::with_catalog(Arc::new(InMemoryCatalog::new(schema)), target, sessions)
    }
    pub fn with_catalog(
        catalog: Arc<dyn Catalog>,
        target: &str,
        sessions: std::collections::BTreeMap<String, Box<dyn EngineSession>>,
    ) -> Result<Self, String> {
        let dialect = sessions.get(target).ok_or("Missing execution engine")?.dialect().to_owned();
        Ok(Self { catalog, target: target.into(), dialect, sessions, #[cfg(feature = "opa")] opa: None })
    }
    /// Bind a host-authenticated identity and policy to every query on this connection.
    #[cfg(feature = "opa")]
    pub fn with_opa(mut self, policy: opa::Policy) -> Self {
        self.opa = Some(policy);
        self
    }
    pub async fn query(&mut self, query: Query) -> Result<Vec<RecordBatch>, String> {
        let snapshot = self.catalog.snapshot().await?;
        let mut request = snapshot.schema.resolve().await?.request(&self.dialect, &query)?;
        request.execution_engine = Some(self.target.clone());
        #[cfg(feature = "opa")]
        { request.opa = self.opa.clone(); }
        let work = orchiddb::compiler::compile(request).await?;
        orchiddb::federation::execute(&work, &mut self.sessions).await
    }
}

/// Source-first connection. SQL adapters and function implementations remain
/// application-owned; no database driver is opened or bundled by this client.
pub struct SourceConnection {
    catalog: Arc<dyn Catalog>,
    #[cfg(feature = "opa")]
    opa: Option<opa::Policy>,
    sources: std::collections::BTreeMap<String, Box<dyn EngineSession>>,
    functions: orchiddb::execution::plan::Functions,
    duckdb: Option<Box<dyn EngineSession>>,
}
pub use orchiddb::execution::plan::{LocalFunction, LazyDuckdb};
impl SourceConnection {
    pub fn new(schema: Schema, sources: std::collections::BTreeMap<String, Box<dyn EngineSession>>) -> Self {
        Self::with_catalog(Arc::new(InMemoryCatalog::new(schema)), sources)
    }
    pub fn with_catalog(catalog: Arc<dyn Catalog>, sources: std::collections::BTreeMap<String, Box<dyn EngineSession>>) -> Self {
        Self { catalog, sources, functions: Default::default(), duckdb: None, #[cfg(feature = "opa")] opa: None }
    }
    pub fn register_function(&mut self, name: impl Into<String>, function: Arc<dyn LocalFunction>) {
        self.functions.insert(name.into(), function);
    }
    /// Supply a lazy application-owned completion adapter. Its query method is
    /// invoked only for a residual DuckDB operation.
    pub fn set_duckdb(&mut self, adapter: Box<dyn EngineSession>) -> Result<(), String> {
        if adapter.dialect() != "duckdb" { return Err("completion binding must use DuckDB".into()); }
        self.duckdb = Some(adapter);
        Ok(())
    }
    /// Bind a host-authenticated identity and policy to every query on this connection.
    #[cfg(feature = "opa")]
    pub fn with_opa(mut self, policy: opa::Policy) -> Self {
        self.opa = Some(policy);
        self
    }
    pub async fn query(&mut self, query: Query) -> Result<orchiddb::execution::stream::BatchStream, String> {
        let snapshot = self.catalog.snapshot().await?;
        // Dialect is a frontend compatibility context; per-source SQL emission
        // is selected by the source-first planner, never by this default.
        let mut request = snapshot.schema.resolve().await?.request("duckdb", &query)?;
        request.engine = Some(orchiddb::execution::ExecutableEngine::DuckDb);
        #[cfg(feature = "opa")]
        { request.opa = self.opa.clone(); }
        let work = orchiddb::compiler::compile(request).await?;
        let plan = work.execution_plan.as_ref().ok_or("missing execution plan")?;
        match self.duckdb.as_mut() {
            Some(engine) => orchiddb::execution::plan::execute(plan, &mut self.sources, &self.functions, Some(engine.as_mut())).await,
            None => orchiddb::execution::plan::execute(plan, &mut self.sources, &self.functions, None).await,
        }
    }
}
