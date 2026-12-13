//! 历史记录：**按空间落库**（开发文档 §4.2 / ADR-002）。
//!
//! # ADR-002 原文要的三件事
//!
//! | 要求 | 本 crate 的落地 |
//! |---|---|
//! | `history.db` 每空间一份 | [`HistoryDb`] 一库一空间；路径由上层给（`platform::AppPaths::space_history_db`） |
//! | `visit` 表带 `space_id` 冗余列 | `visits.space_id TEXT NOT NULL`，**每一行写入都带** |
//! | "全部历史"只做聚合查询 | [`HistorySet::all`] 跨库读出来合并，**不写任何全局库** |
//! | 禁止无 `space_id` 的写入路径 | 写入 API 的第一个参数就是 `SpaceId`，没有"不传空间"的调用形式 |
//!
//! # 为什么还要"库绑定空间"这一层
//!
//! 光有冗余列不够：如果有人把 A 的库文件拷到 B 的目录、或用 B 的空间 id 去打开
//! A 的库，冗余列会被写成 B，而数据其实来自 A——**串空间的记录会以 B 的身份躺在 B 的
//! 历史列表里**。所以 [`HistoryDb::open`] 会把 `space_id` 写进 `meta` 表并**绑定**：
//! 一个库只属于一个空间，用别的空间打开直接 [`HistoryError::SpaceMismatch`]。
//!
//! # 与 Chrome 的差异
//!
//! 索引结构参照 Chrome 的 History 库（`urls` + `visits` 两表），但砍掉了
//! `downloads` / `keyword_search_terms` / `visited_links` 等本产品用不到的表。
//! Chrome 的 `visits` 表**没有** `space_id`（它靠整个 profile 隔离），
//! 我们因为要跨空间做聚合，**故意多带一列冗余**。

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use bridge::SpaceId;
use rusqlite::{params, Connection, OptionalExtension};

/// 库表结构版本（写进 `meta` 表，便于将来做迁移）。
pub const SCHEMA_VERSION: i64 = 1;

/// `meta` 表里存放"本库属于哪个空间"的键名。
const META_SPACE_KEY: &str = "space_id";
const META_VERSION_KEY: &str = "schema_version";

/// 一条访问记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Visit {
    /// 归属空间（来自 `visits.space_id` 冗余列）。
    pub space: SpaceId,
    /// 访问的网址。
    pub url: String,
    /// 页面标题（可能为空：标题常常在加载完成后才到）。
    pub title: String,
    /// 最近一次访问时间（Unix 毫秒）。
    pub visit_time: i64,
    /// 该网址在本空间的累计访问次数。
    pub visit_count: i64,
}

#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
    #[error("历史库 IO 错误：{0}")]
    Io(#[from] std::io::Error),
    #[error("历史库 SQL 错误：{0}")]
    Sql(#[from] rusqlite::Error),
    #[error("历史库 {path} 已绑定空间 {owner}，不能用空间 {other} 打开")]
    SpaceMismatch {
        path: String,
        owner: SpaceId,
        other: SpaceId,
    },
    #[error("URL 不能为空")]
    EmptyUrl,
    #[error("空间 {0} 没有历史库")]
    SpaceNotFound(SpaceId),
    #[error("无痕空间 {0} 不写历史")]
    EphemeralNotAllowed(SpaceId),
}

/// 当前时间（Unix 毫秒）。
///
/// 单独抽出来是为了让测试能传固定时间，也让"时间从哪来"只有一个地方。
pub fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(e) => -(e.duration().as_millis() as i64),
    }
}

/// 相对时间（"刚刚" / "3 分钟前" / "2 天前" / "M/D"）。
///
/// 为什么用相对时间而不是绝对时刻：**绝对时刻要时区**，
/// 而引时区库会拖进一堆传递依赖。相对时间只需要两个时间戳之差，
/// **与时区无关**，也不会算错。
pub fn format_relative_time(now_ms: i64, then_ms: i64) -> String {
    let delta = now_ms - then_ms;
    if delta < 60_000 {
        return "刚刚".to_string();
    }
    let mins = delta / 60_000;
    if mins < 60 {
        return format!("{mins} 分钟前");
    }
    let hours = mins / 60;
    if hours < 24 {
        return format!("{hours} 小时前");
    }
    let days = hours / 24;
    if days < 30 {
        return format!("{days} 天前");
    }
    // 超过 30 天只给月/日（按 UTC 计算；差几个小时不影响"是哪一天"的判断）。
    let (m, d) = civil_from_ms(then_ms);
    format!("{m}/{d}")
}

/// Unix 毫秒 → (月, 日)（UTC，Howard Hinnant 的 civil_from_days 算法）。
fn civil_from_ms(ms: i64) -> (u32, u32) {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (m, d)
}

/// 一个空间的��史库。
///
/// `Connection` 不是 `Sync`，所以用 `Mutex` 包起来——历史写入发生在 CEF 回调线程，
/// 查询发生在 UI 线程，两边都要能进。
pub struct HistoryDb {
    path: PathBuf,
    space: SpaceId,
    conn: Mutex<Connection>,
}

impl HistoryDb {
    /// 打开（或创建）某个空间的历史库，并把库**绑定**到该空间。
    ///
    /// 父目录不存在会自动创建。库已存在但绑定的是别的空间 → 报错。
    pub fn open(path: impl Into<PathBuf>, space: SpaceId) -> Result<Self, HistoryError> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(&path)?;
        Self::init_schema(&conn)?;
        Self::bind_space(&conn, &path, space)?;
        Ok(Self {
            path,
            space,
            conn: Mutex::new(conn),
        })
    }

    /// 建表（幂等）。
    fn init_schema(conn: &Connection) -> Result<(), HistoryError> {
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS meta (
                 k TEXT PRIMARY KEY,
                 v TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS urls (
                 id           INTEGER PRIMARY KEY AUTOINCREMENT,
                 url          TEXT    NOT NULL UNIQUE,
                 title        TEXT    NOT NULL DEFAULT '',
                 visit_count  INTEGER NOT NULL DEFAULT 0,
                 last_visit_time INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS visits (
                 id          INTEGER PRIMARY KEY AUTOINCREMENT,
                 url_id      INTEGER NOT NULL REFERENCES urls(id) ON DELETE CASCADE,
                 space_id    TEXT    NOT NULL,
                 visit_time  INTEGER NOT NULL,
                 transition  INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS idx_visits_space_time
                 ON visits(space_id, visit_time DESC);
             CREATE INDEX IF NOT EXISTS idx_visits_url ON visits(url_id);
             CREATE INDEX IF NOT EXISTS idx_urls_last ON urls(last_visit_time DESC);",
        )?;
        Ok(())
    }

    /// 把库绑定到空间：一个库只属于一个空间。
    fn bind_space(conn: &Connection, path: &Path, space: SpaceId) -> Result<(), HistoryError> {
        let owner: Option<String> = conn
            .query_row(
                "SELECT v FROM meta WHERE k = ?1",
                params![META_SPACE_KEY],
                |row| row.get(0),
            )
            .optional()?;

        if let Some(owner) = owner {
            if owner != space.to_string() {
                return Err(HistoryError::SpaceMismatch {
                    path: path.display().to_string(),
                    owner: parse_space(&owner).unwrap_or(space),
                    other: space,
                });
            }
        } else {
            conn.execute(
                "INSERT INTO meta(k, v) VALUES(?1, ?2)",
                params![META_SPACE_KEY, space.to_string()],
            )?;
        }
        conn.execute(
            "INSERT OR REPLACE INTO meta(k, v) VALUES(?1, ?2)",
            params![META_VERSION_KEY, SCHEMA_VERSION.to_string()],
        )?;
        Ok(())
    }

    /// 本库绑定的空间。
    pub fn space(&self) -> SpaceId {
        self.space
    }

    /// 库文件路径（诊断/验收用）。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 记录一次访问。
    ///
    /// `visits.space_id` 冗余列由**本库绑定的空间**填，写入方无权指定——
    /// 这就是"禁止无 `space_id` 的写入路径"在代码里的样子。
    pub fn record(
        &self,
        url: &str,
        title: &str,
        visit_time_ms: i64,
    ) -> Result<Visit, HistoryError> {
        let url = url.trim();
        if url.is_empty() {
            return Err(HistoryError::EmptyUrl);
        }
        let title = title.trim();
        let conn = self
            .conn
            .lock()
            .map_err(|_| HistoryError::Io(std::io::Error::other("历史库连接锁被毒化")))?;

        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO urls(url, title, visit_count, last_visit_time)
             VALUES(?1, ?2, 1, ?3)
             ON CONFLICT(url) DO UPDATE SET
                 visit_count = visit_count + 1,
                 last_visit_time = excluded.last_visit_time,
                 title = CASE WHEN excluded.title <> '' THEN excluded.title ELSE urls.title END",
            params![url, title, visit_time_ms],
        )?;
        let url_id: i64 =
            tx.query_row("SELECT id FROM urls WHERE url = ?1", params![url], |row| {
                row.get(0)
            })?;
        tx.execute(
            "INSERT INTO visits(url_id, space_id, visit_time) VALUES(?1, ?2, ?3)",
            params![url_id, self.space.to_string(), visit_time_ms],
        )?;
        let visit_count: i64 = tx.query_row(
            "SELECT visit_count FROM urls WHERE id = ?1",
            params![url_id],
            |row| row.get(0),
        )?;
        tx.commit()?;

        Ok(Visit {
            space: self.space,
            url: url.to_string(),
            title: title.to_string(),
            visit_time: visit_time_ms,
            visit_count,
        })
    }

    /// 只改标题（页面标题常常在加载完成后才到）。
    pub fn update_title(&self, url: &str, title: &str) -> Result<(), HistoryError> {
        let title = title.trim();
        if title.is_empty() {
            return Ok(());
        }
        let conn = self
            .conn
            .lock()
            .map_err(|_| HistoryError::Io(std::io::Error::other("历史库连接锁被毒化")))?;
        conn.execute(
            "UPDATE urls SET title = ?2 WHERE url = ?1",
            params![url.trim(), title],
        )?;
        Ok(())
    }

    /// 本空间的访问记录（按最近访问倒序）。
    ///
    /// 条件里**同时**按 `space_id` 过滤：即便库里混进了别的空间的行（正常路径下不可能），
    /// 这里也只会返回本空间的。
    pub fn list(&self, limit: usize) -> Result<Vec<Visit>, HistoryError> {
        self.query(
            "SELECT u.url, u.title, u.visit_count, MAX(v.visit_time) AS last_visit
             FROM visits v JOIN urls u ON u.id = v.url_id
             WHERE v.space_id = ?1
             GROUP BY u.id
             ORDER BY last_visit DESC
             LIMIT ?2",
            vec![&self.space.to_string(), &(limit as i64)],
        )
    }

    /// 按关键字搜索本空间的访问记录（网址或标题包含关键字）。
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<Visit>, HistoryError> {
        let like = format!("%{}%", query.trim());
        self.query(
            "SELECT u.url, u.title, u.visit_count, MAX(v.visit_time) AS last_visit
             FROM visits v JOIN urls u ON u.id = v.url_id
             WHERE v.space_id = ?1 AND (u.url LIKE ?2 OR u.title LIKE ?2)
             GROUP BY u.id
             ORDER BY last_visit DESC
             LIMIT ?3",
            vec![&self.space.to_string(), &like, &(limit as i64)],
        )
    }

    /// 查询辅助：所有查询都自带 `space_id = ?` 这一条。
    fn query(
        &self,
        sql: &str,
        args: Vec<&dyn rusqlite::ToSql>,
    ) -> Result<Vec<Visit>, HistoryError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| HistoryError::Io(std::io::Error::other("历史库连接锁被毒化")))?;
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), map_row(self.space))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// 清空本空间的历史（配合"清理空间数据"）。
    pub fn clear(&self) -> Result<(), HistoryError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| HistoryError::Io(std::io::Error::other("历史库连接锁被毒化")))?;
        let tx = conn.unchecked_transaction()?;
        tx.execute("DELETE FROM visits", [])?;
        tx.execute("DELETE FROM urls", [])?;
        tx.commit()?;
        Ok(())
    }

    /// 统计：本空间的记录条数与去重网址数。
    pub fn stats(&self) -> Result<(i64, i64), HistoryError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| HistoryError::Io(std::io::Error::other("历史库连接锁被毒化")))?;
        let visits: i64 = conn.query_row(
            "SELECT COUNT(*) FROM visits WHERE space_id = ?1",
            params![self.space.to_string()],
            |row| row.get(0),
        )?;
        let urls: i64 = conn.query_row(
            "SELECT COUNT(DISTINCT url_id) FROM visits WHERE space_id = ?1",
            params![self.space.to_string()],
            |row| row.get(0),
        )?;
        Ok((visits, urls))
    }
}

/// 多个空间的历史库集合：**"全部历史"的聚合入口**。
///
/// 聚合只做**读**：跨库把记录读出来、按时间合并排序。
/// 绝不存在"写进一个全局历史库"的路径——那会让隔离退化成"写的时候打标签"。
pub struct HistorySet {
    dbs: Vec<HistoryDb>,
}

impl HistorySet {
    /// 打开一组空间的历史库（路径与空间的对应由调用方给）。
    pub fn open(spaces: &[(SpaceId, PathBuf)]) -> Result<Self, HistoryError> {
        let mut dbs = Vec::with_capacity(spaces.len());
        for (space, path) in spaces {
            dbs.push(HistoryDb::open(path.clone(), *space)?);
        }
        Ok(Self { dbs })
    }

    /// 已打开的空间列表。
    pub fn spaces(&self) -> Vec<SpaceId> {
        self.dbs.iter().map(|db| db.space()).collect()
    }

    /// 取某个空间的库。
    pub fn db(&self, space: SpaceId) -> Option<&HistoryDb> {
        self.dbs.iter().find(|db| db.space() == space)
    }

    /// 记录一次访问（空间必须已打开）。
    pub fn record(
        &self,
        space: SpaceId,
        url: &str,
        title: &str,
        visit_time_ms: i64,
    ) -> Result<Visit, HistoryError> {
        let db = self.db(space).ok_or(HistoryError::SpaceNotFound(space))?;
        db.record(url, title, visit_time_ms)
    }

    /// 某个空间的历史。
    pub fn list(&self, space: SpaceId, limit: usize) -> Result<Vec<Visit>, HistoryError> {
        let db = self.db(space).ok_or(HistoryError::SpaceNotFound(space))?;
        db.list(limit)
    }

    /// **"全部历史"聚合视图**：跨空间读出来合并，按最近访问倒序。
    ///
    /// 注意这是纯读操作——不产生任何全局库文件。
    pub fn all(&self, limit: usize) -> Result<Vec<Visit>, HistoryError> {
        let mut all: Vec<Visit> = Vec::new();
        for db in &self.dbs {
            // 每个库先取够 limit 条，再在内存里合并——聚合本来就是只读的。
            all.extend(db.list(limit)?);
        }
        all.sort_by_key(|v| std::cmp::Reverse(v.visit_time));
        all.truncate(limit);
        Ok(all)
    }

    /// 清空某个空间的历史。
    pub fn clear_space(&self, space: SpaceId) -> Result<(), HistoryError> {
        let db = self.db(space).ok_or(HistoryError::SpaceNotFound(space))?;
        db.clear()
    }
}

/// 从字符串还原空间 id（解析不了就返回 `None`）。
fn parse_space(s: &str) -> Option<SpaceId> {
    uuid::Uuid::parse_str(s).ok().map(SpaceId::from_uuid)
}

/// 行 → [`Visit`] 的映射（所有查询共用同一个闭包类型）。
fn map_row(space: SpaceId) -> impl Fn(&rusqlite::Row<'_>) -> rusqlite::Result<Visit> {
    move |row| {
        Ok(Visit {
            space,
            url: row.get(0)?,
            title: row.get(1)?,
            visit_count: row.get(2)?,
            visit_time: row.get(3)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rb-history-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::remove_dir_all(&dir).ok();
        dir
    }

    #[test]
    fn records_and_lists_within_one_space() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tmp_dir("one");
        let space = SpaceId::new();
        let db = HistoryDb::open(dir.join("history.db"), space)?;

        db.record("https://a.example/", "甲", 1_000)?;
        db.record("https://b.example/", "乙", 2_000)?;

        let list = db.list(10)?;
        assert_eq!(list.len(), 2);
        // 按时间倒序。
        assert_eq!(list[0].url, "https://b.example/");
        assert_eq!(list[1].url, "https://a.example/");
        assert!(list.iter().all(|v| v.space == space));

        std::fs::remove_dir_all(&dir).ok();
        Ok(())
    }

    #[test]
    fn spaces_are_isolated() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tmp_dir("iso");
        let a = SpaceId::new();
        let b = SpaceId::new();
        let db_a = HistoryDb::open(dir.join("a").join("history.db"), a)?;
        let db_b = HistoryDb::open(dir.join("b").join("history.db"), b)?;

        db_a.record("https://only-a.example/", "A 站", 1_000)?;
        db_b.record("https://only-b.example/", "B 站", 2_000)?;

        let la = db_a.list(10)?;
        let lb = db_b.list(10)?;
        assert_eq!(la.len(), 1);
        assert_eq!(lb.len(), 1);
        assert_eq!(la[0].url, "https://only-a.example/");
        assert_eq!(lb[0].url, "https://only-b.example/");
        // A 的列表里**不可能**出现 B 的网址。
        assert!(!la.iter().any(|v| v.url.contains("only-b")));
        assert!(!lb.iter().any(|v| v.url.contains("only-a")));

        std::fs::remove_dir_all(&dir).ok();
        Ok(())
    }

    #[test]
    fn same_url_in_two_spaces_keeps_counts_apart() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tmp_dir("same-url");
        let a = SpaceId::new();
        let b = SpaceId::new();
        let db_a = HistoryDb::open(dir.join("a").join("history.db"), a)?;
        let db_b = HistoryDb::open(dir.join("b").join("history.db"), b)?;

        db_a.record("https://x.example/", "X", 1_000)?;
        db_a.record("https://x.example/", "X", 2_000)?;
        db_b.record("https://x.example/", "X", 3_000)?;

        let la = db_a.list(10)?;
        let lb = db_b.list(10)?;
        assert_eq!(la.len(), 1);
        assert_eq!(lb.len(), 1);
        assert_eq!(la[0].visit_count, 2);
        assert_eq!(lb[0].visit_count, 1);

        std::fs::remove_dir_all(&dir).ok();
        Ok(())
    }

    #[test]
    fn db_is_bound_to_its_space() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tmp_dir("bind");
        let a = SpaceId::new();
        let b = SpaceId::new();
        let path = dir.join("history.db");

        let db = HistoryDb::open(&path, a)?;
        db.record("https://a.example/", "A", 1_000)?;
        // 同一个库再开一次、还是同一个空间 → 没问题。
        let again = HistoryDb::open(&path, a)?;
        assert_eq!(again.list(10)?.len(), 1);

        // 换个空间打开同一个库 → 必须被拒。
        match HistoryDb::open(&path, b) {
            Err(HistoryError::SpaceMismatch { owner, other, .. }) => {
                assert_eq!(owner, a);
                assert_eq!(other, b);
            }
            Err(e) => panic!("应该拒绝跨空间打开，实际错误：{e}"),
            Ok(_) => panic!("应该拒绝跨空间打开，却成功了"),
        }

        std::fs::remove_dir_all(&dir).ok();
        Ok(())
    }

    #[test]
    fn every_visit_row_carries_space_id() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tmp_dir("redundant");
        let space = SpaceId::new();
        let db = HistoryDb::open(dir.join("history.db"), space)?;
        db.record("https://a.example/", "甲", 1_000)?;

        // 直接查库：visits 每一行都必须带 space_id，且等于绑定空间。
        let conn = db.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT space_id FROM visits")
            .map_err(Box::<dyn std::error::Error>::from)?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(Box::<dyn std::error::Error>::from)?;
        let mut count = 0;
        for row in rows {
            let sid = row.map_err(Box::<dyn std::error::Error>::from)?;
            assert_eq!(sid, space.to_string());
            count += 1;
        }
        assert_eq!(count, 1);
        drop(stmt);
        drop(conn);

        std::fs::remove_dir_all(&dir).ok();
        Ok(())
    }

    #[test]
    fn aggregate_merges_across_spaces() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tmp_dir("agg");
        let a = SpaceId::new();
        let b = SpaceId::new();
        let set = HistorySet::open(&[
            (a, dir.join("a").join("history.db")),
            (b, dir.join("b").join("history.db")),
        ])?;

        set.record(a, "https://a.example/", "A", 1_000)?;
        set.record(b, "https://b.example/", "B", 3_000)?;
        set.record(a, "https://a2.example/", "A2", 2_000)?;

        let all = set.all(10)?;
        assert_eq!(all.len(), 3);
        // 按时间倒序：B(3000) → A2(2000) → A(1000)。
        assert_eq!(all[0].url, "https://b.example/");
        assert_eq!(all[1].url, "https://a2.example/");
        assert_eq!(all[2].url, "https://a.example/");
        // 每一行都带自己的空间归属（聚合视图要靠它上色）。
        assert_eq!(all[0].space, b);
        assert_eq!(all[1].space, a);
        assert_eq!(all[2].space, a);

        // 聚合是**只读**的：不该凭空多出全局库文件。
        assert!(!dir.join("global").exists());

        std::fs::remove_dir_all(&dir).ok();
        Ok(())
    }

    #[test]
    fn list_of_unknown_space_is_rejected() {
        let set = HistorySet::open(&[]).unwrap_or_else(|_| unreachable!());
        // 空集合：任何空间都查不到。
        assert!(set.list(SpaceId::new(), 10).is_err());
    }

    #[test]
    fn clear_only_touches_its_own_space() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tmp_dir("clear");
        let a = SpaceId::new();
        let b = SpaceId::new();
        let set = HistorySet::open(&[
            (a, dir.join("a").join("history.db")),
            (b, dir.join("b").join("history.db")),
        ])?;
        set.record(a, "https://a.example/", "A", 1_000)?;
        set.record(b, "https://b.example/", "B", 1_000)?;

        set.clear_space(a)?;
        assert_eq!(set.list(a, 10)?.len(), 0);
        assert_eq!(set.list(b, 10)?.len(), 1);

        std::fs::remove_dir_all(&dir).ok();
        Ok(())
    }

    #[test]
    fn empty_url_is_rejected() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tmp_dir("empty");
        let space = SpaceId::new();
        let db = HistoryDb::open(dir.join("history.db"), space)?;
        assert!(matches!(
            db.record("   ", "空", 1),
            Err(HistoryError::EmptyUrl)
        ));
        std::fs::remove_dir_all(&dir).ok();
        Ok(())
    }

    #[test]
    fn title_update_does_not_add_a_visit() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tmp_dir("title");
        let space = SpaceId::new();
        let db = HistoryDb::open(dir.join("history.db"), space)?;
        db.record("https://a.example/", "", 1_000)?;
        db.update_title("https://a.example/", "后来的标题")?;
        let list = db.list(10)?;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title, "后来的标题");
        assert_eq!(list[0].visit_count, 1);
        std::fs::remove_dir_all(&dir).ok();
        Ok(())
    }

    #[test]
    fn stats_count_visits_and_distinct_urls() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tmp_dir("stats");
        let space = SpaceId::new();
        let db = HistoryDb::open(dir.join("history.db"), space)?;
        db.record("https://a.example/", "A", 1_000)?;
        db.record("https://a.example/", "A", 2_000)?;
        db.record("https://b.example/", "B", 3_000)?;
        let (visits, urls) = db.stats()?;
        assert_eq!(visits, 3);
        assert_eq!(urls, 2);
        std::fs::remove_dir_all(&dir).ok();
        Ok(())
    }
}
