use std::sync::Arc;

use flaggo_analysis_workspace::LocalWorkspaceProvider;
use flaggo_core_conformance::admission::c04_c10_admission_recovery;
use flaggo_executable_store::SqliteContractAuthority;
use flaggo_expression::ExpressionCompiler;

#[tokio::test]
async fn admission_and_recovery_do_not_require_a_live_workspace_claim() {
    let directory = tempfile::tempdir().unwrap();
    let provider =
        Arc::new(LocalWorkspaceProvider::new(directory.path().join("workspaces")).unwrap());
    let path = directory.path().join("authority.db");
    let open =
        || SqliteContractAuthority::open(&path, Some(Arc::new(ExpressionCompiler::default())));
    let first = Arc::new(open().await.unwrap());
    first.initialize().await.unwrap();
    let second = Arc::new(open().await.unwrap());
    c04_c10_admission_recovery(first.clone(), second.clone(), provider).await;
    first.close().await;
    second.close().await;
}
