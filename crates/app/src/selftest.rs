//! 领域自检：不依赖 CEF，验证"跨空间串数据"这类缺陷在 API 层就被挡住。
//!
//! 这是 P0 的验收物：`cargo run -p app -- --selftest` 全绿，
//! 说明四条 ADR 的核心约束（书签无 space、历史按空间、扩展默认禁、凭据按空间）已落到类型上。

use anyhow::{bail, Result};

use bridge::{ExtId, Origin, SpaceId};
use core_autofill::{AutofillError, TicketIssuer};
use core_bookmarks::BookmarksFile;
use core_ext::SpaceExtState;
use core_space::{SpaceManager, SpaceSpec};
use core_tabs::TabManager;
use core_vault::{MemoryVault, NewCredential, Secret, UnlockMode, Vault};

/// 一条自检项：名称 + 无参断言函数。
type Check = (&'static str, fn() -> Result<()>);

pub fn run() -> Result<()> {
    println!("== 领域自检（无 CEF）==\n");

    let checks: Vec<Check> = vec![
        (
            "书签全局唯一：序列化结果无 space 字段（ADR-001）",
            check_bookmarks_global,
        ),
        (
            "历史按空间：两空间解析到不同 db（ADR-002）",
            check_history_per_space,
        ),
        (
            "历史按空间：写进去互不可见、聚合能看见（ADR-002）",
            check_history_isolation,
        ),
        ("无痕空间默认禁用扩展（ADR-003 / D9）", check_ext_default),
        ("凭据按空间：跨空间 reveal 被拒（S10）", check_vault_space),
        ("填充 ticket 一次性（§5.2）", check_ticket),
        (
            "跨空间填充为 0；无痕空间不签发 ticket（M3）",
            check_cross_space_fill,
        ),
        ("标签跨空间操作被拒（D2/D3）", check_tab_space),
    ];

    let total = checks.len();
    let mut pass = 0usize;
    for (name, f) in checks {
        match f() {
            Ok(()) => {
                pass += 1;
                println!("  ✓ {name}");
            }
            Err(e) => println!("  ✗ {name}\n      {e}"),
        }
    }

    println!("\n结果：{pass}/{total} 通过");
    if pass < total {
        bail!("自检未全绿，先修领域约束再进 P1");
    }
    Ok(())
}

fn check_bookmarks_global() -> Result<()> {
    let file = BookmarksFile::empty();
    let json = serde_json::to_string(&file)?;
    if json.contains("\"space\"") {
        bail!("书签 JSON 里出现了 space 字段，违反 ADR-001");
    }
    Ok(())
}

fn check_history_per_space() -> Result<()> {
    let paths = platform::AppPaths::at("/tmp/rust-browser-selftest");
    let a = SpaceId::new();
    let b = SpaceId::new();
    if paths.space_history_db(a) == paths.space_history_db(b) {
        bail!("两个空间解析到同一个 history.db，隔离失效");
    }
    Ok(())
}

/// 历史隔离的**真刀真枪**版：真的写两个库，再互相看不见。
///
/// 上一条只证明"路径不同"，这一条证明"**数据**不同"：
/// - A 空间写入的 URL 不出现在 B 空间的列表里；
/// - "全部历史"聚合视图能看到两条，且各自带空间归属；
/// - 用 B 的身份打开 A 的库会被**直接拒绝**（库与空间绑定）。
fn check_history_isolation() -> Result<()> {
    use core_history::{HistoryDb, HistoryError, HistorySet};

    let dir = std::env::temp_dir().join(format!("rb-selftest-history-{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();

    let a = SpaceId::new();
    let b = SpaceId::new();
    let path_a = dir.join("a").join("history.db");
    let path_b = dir.join("b").join("history.db");

    let db_a = HistoryDb::open(&path_a, a)?;
    let db_b = HistoryDb::open(&path_b, b)?;
    db_a.record("https://only-a.example/", "A 站", 1_000)?;
    db_b.record("https://only-b.example/", "B 站", 2_000)?;

    let list_a = db_a.list(10)?;
    let list_b = db_b.list(10)?;
    if list_a.len() != 1 || list_b.len() != 1 {
        bail!(
            "各空间应各有 1 条，实际 {} / {}",
            list_a.len(),
            list_b.len()
        );
    }
    if list_a[0].url != "https://only-a.example/" {
        bail!("A 空间里出现了别人的记录：{}", list_a[0].url);
    }
    if list_b[0].url != "https://only-b.example/" {
        bail!("B 空间里出现了别人的记录：{}", list_b[0].url);
    }

    // 聚合视图：两条都在，且各自带空间归属。
    let set = HistorySet::open(&[(a, path_a.clone()), (b, path_b.clone())])?;
    let all = set.all(10)?;
    if all.len() != 2 {
        bail!("聚合视图应有 2 条，实际 {}", all.len());
    }
    if !all.iter().any(|v| v.space == a) || !all.iter().any(|v| v.space == b) {
        bail!("聚合视图的记录丢了空间归属");
    }

    // 库与空间绑定：用 B 的身份打开 A 的库必须被拒。
    match HistoryDb::open(&path_a, b) {
        Err(HistoryError::SpaceMismatch { .. }) => {}
        Err(e) => bail!("跨空间打开历史库被拒，但原因不对：{e}"),
        Ok(_) => bail!("跨空间打开历史库竟然成功了，隔离失效"),
    }

    std::fs::remove_dir_all(&dir).ok();
    Ok(())
}

fn check_ext_default() -> Result<()> {
    let m = core_space::InMemorySpaceManager::new();
    let sp = m.create(SpaceSpec::ephemeral("无痕"))?;
    let st = SpaceExtState::initial(&sp, ExtId::new());
    if st.enabled {
        bail!("无痕空间扩展默认被启用，违反 ADR-003");
    }
    Ok(())
}

fn check_vault_space() -> Result<()> {
    let v = MemoryVault::new();
    v.unlock(UnlockMode::OsKeychain)?;
    let a = SpaceId::new();
    let b = SpaceId::new();
    let origin = Origin::parse("https://example.com")?;
    let id = v.save(NewCredential {
        space: a,
        origin,
        username: "alice".into(),
        secret: Secret::new("p@ss"),
        note: None,
    })?;
    // 注意：这里不能 `{other:?}`——`Secret` 刻意没实现 Debug（红线 S1），
    // 编译器会直接拦住。跨空间成功返回明文时必须单独处理。
    match v.reveal(b, id) {
        Err(core_vault::VaultError::SpaceMismatch { .. }) => Ok(()),
        Ok(_) => bail!("跨空间 reveal 竟然成功，隔离失效"),
        Err(e) => bail!("跨空间 reveal 被拒绝，但原因不对：{e}"),
    }
}

fn check_ticket() -> Result<()> {
    let m = core_space::InMemorySpaceManager::new();
    let sp = m.create(SpaceSpec::persistent("工作"))?;
    let origin = Origin::parse("https://bank.example")?;
    let issuer = TicketIssuer::default();
    let t = issuer.issue(&sp, origin.clone())?;

    if t.verify(sp.id(), &origin).is_err() {
        bail!("首次校验应通过");
    }
    match t.verify(sp.id(), &origin) {
        Err(AutofillError::Reused) => Ok(()),
        other => bail!("ticket 复用未被拒绝：{other:?}"),
    }
}

/// M3 的隔离矩阵断言：A 空间签发的 ticket 在 B 空间**一次都不能用**；
/// 无痕空间连 ticket 都签不出来（D8，从源头拒绝而不是"填完再擦"）。
fn check_cross_space_fill() -> Result<()> {
    let m = core_space::InMemorySpaceManager::new();
    let a = m.create(SpaceSpec::persistent("甲"))?;
    let b = m.create(SpaceSpec::persistent("乙"))?;
    let eph = m.create(SpaceSpec::ephemeral("无痕"))?;
    let origin = Origin::parse("https://bank.example")?;
    let issuer = TicketIssuer::default();

    let ticket = issuer.issue(&a, origin.clone())?;
    match ticket.verify(b.id(), &origin) {
        Err(AutofillError::SpaceMismatch) => {}
        other => bail!("跨空间填充未被拒绝：{other:?}"),
    }
    // 被拒的校验**不应消耗** ticket：真实调用方拿它再去试别的空间也不该成功。
    match ticket.verify(a.id(), &origin) {
        Ok(()) => {}
        other => bail!("跨空间拒绝后本空间 ticket 失效了：{other:?}"),
    }
    match issuer.issue(&eph, origin) {
        Err(AutofillError::EphemeralForbidden) => Ok(()),
        other => bail!("无痕空间竟签出了填充 ticket：{other:?}"),
    }
}

fn check_tab_space() -> Result<()> {
    let a = SpaceId::new();
    let b = SpaceId::new();
    let mut mgr = TabManager::new();
    let tab = mgr.open(a, "https://example.com")?;
    match mgr.close(b, tab) {
        Err(core_tabs::TabError::SpaceMismatch { .. }) => Ok(()),
        other => bail!("跨空间关闭未被拒绝：{other:?}"),
    }
}
