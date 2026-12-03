//! regiad：Host daemon。S0 任务 6.x 实现。

fn main() {
    println!(
        "regiad {} (protocol {:?})",
        env!("CARGO_PKG_VERSION"),
        regia_protocol::ProtocolVersion::CURRENT
    );
}
