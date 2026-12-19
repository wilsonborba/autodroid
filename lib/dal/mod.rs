pub mod local;
pub mod remote;

pub use local::{DbDialect, DbError, DbPool};
pub use remote::{CouchDbClient, RemoteClients, RemoteError};
