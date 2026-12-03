//! fake Adapter 的契约测试：走公开的契约套件，确保套件本身可用且 fake 全部通过。

use regia_providers::contract::{ContractScenario, ScenarioReport, assert_fake_contract};

#[tokio::test]
async fn fake_passes_full_contract_suite() {
    let reports = assert_fake_contract()
        .await
        .unwrap_or_else(|e| panic!("fake adapter violated the provider contract:\n{e}"));
    assert_eq!(
        reports.len(),
        ContractScenario::ALL.len(),
        "all scenarios should be reported"
    );
    assert!(
        reports.iter().all(|r| matches!(r, ScenarioReport::Passed(_))),
        "unexpected scenario report: {reports:?}"
    );
}
