//! 录像计划的定时截图：落盘、按天列出、读回、按保留期清理。
//!
//! 与通道缩略图（`handlers/device_query.rs`，每个通道只留最新一张）不同，
//! 定时截图是**带时刻的历史图片**：录像计划开了「定时截图」后，调度器在录像
//! 进行期间每隔 `server.timed_snapshot_interval_secs` 从流里取一帧存下来，
//! 归档成 `{snapshot_dir}/timed/{device}_{channel}/{YYYYMMDD}/{HHMMSS}.jpg`，
//! 由回放页按天浏览。
//!
//! 目录与文件名用**本地时间**：计划时段本来就是按本地时间表达的（见
//! `scheduler/record_plan.rs` 的 tick），截图时刻与它同一口径，页面按日期查
//! 才对得上。这里只做纯文件操作，不碰 ZLM / AppState。

use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local, NaiveDate, NaiveTime, SubsecRound};

/// 一张已落盘的定时截图。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimedSnapshot {
    pub date: NaiveDate,
    pub time: NaiveTime,
    pub path: PathBuf,
}

impl TimedSnapshot {
    /// 对外 URL 的最后一节：14 位本地时间 `YYYYMMDDHHMMSS`。
    pub fn stamp(&self) -> String {
        format!(
            "{}{}",
            self.date.format("%Y%m%d"),
            self.time.format("%H%M%S")
        )
    }
}

/// 与通道缩略图（`handlers/device_query.rs::snapshot_file_name`）同一份白名单：
/// 国标编号是数字，其余字符一律滤掉，目录名里不可能出现路径分隔符。
fn clean_id(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect()
}

fn channel_dir(base: &Path, device_id: &str, channel_id: &str) -> PathBuf {
    base.join("timed")
        .join(format!("{}_{}", clean_id(device_id), clean_id(channel_id)))
}

fn date_dir(base: &Path, device_id: &str, channel_id: &str, date: NaiveDate) -> PathBuf {
    channel_dir(base, device_id, channel_id).join(date.format("%Y%m%d").to_string())
}

/// 把从流里取到的一帧落盘，返回这张图（时刻取整到秒；同一秒内的两次截图
/// 后一次覆盖前一次）。先写 `.tmp` 再 rename，读的一方不会读到半张图。
pub fn save(
    base: &Path,
    device_id: &str,
    channel_id: &str,
    at: DateTime<Local>,
    bytes: &[u8],
) -> io::Result<TimedSnapshot> {
    let date = at.date_naive();
    let time = at.time().trunc_subsecs(0);
    let dir = date_dir(base, device_id, channel_id, date);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}.jpg", time.format("%H%M%S")));
    let tmp = path.with_extension("jpg.tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, &path)?;
    Ok(TimedSnapshot { date, time, path })
}

/// 某通道某一天的截图，按时刻升序。只认本模块自己命名的文件
/// （`HHMMSS.jpg`），目录里的其它东西一律跳过。
pub fn list_day(
    base: &Path,
    device_id: &str,
    channel_id: &str,
    date: NaiveDate,
) -> io::Result<Vec<TimedSnapshot>> {
    let dir = date_dir(base, device_id, channel_id, date);
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let path = entry?.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(stem) = name.strip_suffix(".jpg") else {
            continue;
        };
        // 往返比较：`990000`（不存在的小时）或带前导垃圾的名字解析不出来；
        // 解析出来的值再格式化必须与原名逐字相同。
        let Ok(time) = NaiveTime::parse_from_str(stem, "%H%M%S") else {
            continue;
        };
        if time.format("%H%M%S").to_string() != stem {
            continue;
        }
        out.push(TimedSnapshot { date, time, path });
    }
    out.sort_by_key(|s| s.time);
    Ok(out)
}

/// 解析 URL 里的 14 位时刻戳；位数、数字、日期合法性任一不满足都是 `None`。
pub fn parse_stamp(stamp: &str) -> Option<(NaiveDate, NaiveTime)> {
    if stamp.len() != 14 || !stamp.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let date = NaiveDate::parse_from_str(&stamp[..8], "%Y%m%d").ok()?;
    let time = NaiveTime::parse_from_str(&stamp[8..], "%H%M%S").ok()?;
    Some((date, time))
}

/// 按时刻戳读回一张图。戳不合法、文件不存在或为空都返回 `None`。
pub fn load(
    base: &Path,
    device_id: &str,
    channel_id: &str,
    stamp: &str,
) -> io::Result<Option<Vec<u8>>> {
    let Some((date, time)) = parse_stamp(stamp) else {
        return Ok(None);
    };
    let path =
        date_dir(base, device_id, channel_id, date).join(format!("{}.jpg", time.format("%H%M%S")));
    match std::fs::read(&path) {
        Ok(bytes) if !bytes.is_empty() => Ok(Some(bytes)),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// 删除 `today - days` 之前的日期目录（保留今天在内共 `days + 1` 天），
/// 返回删掉的文件数。清空的通道目录一并删掉；不是日期名的目录不动。
/// 目录不存在不算错误（从没开过定时截图的部署就是这样）。
pub fn delete_older_than(base: &Path, today: NaiveDate, days: u32) -> io::Result<usize> {
    let mut removed = 0;
    let root = base.join("timed");
    let channels = match std::fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    for channel in channels {
        let channel = channel?.path();
        if !channel.is_dir() {
            continue;
        }
        let dates = match std::fs::read_dir(&channel) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for date in dates {
            let date = date?.path();
            if !date.is_dir() {
                continue;
            }
            let Some(name) = date.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Ok(parsed) = NaiveDate::parse_from_str(name, "%Y%m%d") else {
                continue;
            };
            if parsed.format("%Y%m%d").to_string() != name {
                continue;
            }
            if (today - parsed).num_days() > i64::from(days) {
                removed += count_files(&date)?;
                std::fs::remove_dir_all(&date)?;
            }
        }
        if std::fs::read_dir(&channel)?.next().is_none() {
            let _ = std::fs::remove_dir(&channel);
        }
    }
    Ok(removed)
}

fn count_files(dir: &Path) -> io::Result<usize> {
    let mut n = 0;
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            n += count_files(&path)?;
        } else {
            n += 1;
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    const DEV: &str = "34020000001320000001";
    const CH: &str = "34020000001310000001";

    /// 每个用例一个独立目录（`std::env::temp_dir` 下按用例名 + 进程号区分）。
    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("gbserver-timed-snap-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn at(y: i32, m: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(y, m, d, h, mi, s).unwrap()
    }

    fn day(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn saved_snapshots_are_listed_by_day_and_read_back_by_stamp() {
        let base = scratch("roundtrip");
        let first = save(&base, DEV, CH, at(2026, 12, 2, 10, 5, 0), b"later-frame").unwrap();
        let second = save(&base, DEV, CH, at(2026, 12, 2, 10, 0, 3), b"earlier-frame").unwrap();
        assert_eq!(first.stamp(), "20261202100500");
        assert_eq!(second.stamp(), "20261202100003");

        let listed = list_day(&base, DEV, CH, day(2026, 12, 2)).unwrap();
        let stamps: Vec<String> = listed.iter().map(TimedSnapshot::stamp).collect();
        assert_eq!(stamps, ["20261202100003", "20261202100500"], "按时刻升序");

        assert_eq!(
            load(&base, DEV, CH, "20261202100500").unwrap(),
            Some(b"later-frame".to_vec())
        );
        assert_eq!(
            load(&base, DEV, CH, "20261202100003").unwrap(),
            Some(b"earlier-frame".to_vec())
        );
        assert!(
            load(&base, DEV, CH, "20261202100400").unwrap().is_none(),
            "没抓过的时刻"
        );
        assert!(
            list_day(&base, DEV, CH, day(2026, 12, 1))
                .unwrap()
                .is_empty(),
            "别的日期是空的，不是错误"
        );
        assert!(base
            .join("timed/34020000001320000001_34020000001310000001/20261202/100500.jpg")
            .is_file());
    }

    #[test]
    fn two_snapshots_in_the_same_second_keep_the_later_one() {
        let base = scratch("same-second");
        save(&base, DEV, CH, at(2026, 12, 2, 10, 0, 0), b"old").unwrap();
        save(&base, DEV, CH, at(2026, 12, 2, 10, 0, 0), b"new").unwrap();
        let listed = list_day(&base, DEV, CH, day(2026, 12, 2)).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            load(&base, DEV, CH, &listed[0].stamp()).unwrap(),
            Some(b"new".to_vec())
        );
    }

    #[test]
    fn only_our_jpeg_files_are_listed() {
        let base = scratch("foreign");
        save(&base, DEV, CH, at(2026, 12, 2, 10, 0, 0), b"real").unwrap();
        let dir = base
            .join("timed")
            .join(format!("{DEV}_{CH}"))
            .join("20261202");
        std::fs::write(dir.join("100100.png"), b"png").unwrap();
        std::fs::write(dir.join("notes.txt"), b"txt").unwrap();
        std::fs::write(dir.join("100200.jpg.tmp"), b"half").unwrap();
        std::fs::write(dir.join("990000.jpg"), b"bad hour").unwrap();
        // 位数不对但能被解析成 1:00:00 的名字：格式化回去与原名不一致，不算截图
        std::fs::write(dir.join("10000.jpg"), b"odd digits").unwrap();
        std::fs::create_dir(dir.join("100300.jpg.dir")).unwrap();

        let listed = list_day(&base, DEV, CH, day(2026, 12, 2)).unwrap();
        assert_eq!(
            listed.iter().map(TimedSnapshot::stamp).collect::<Vec<_>>(),
            ["20261202100000"],
            "只认 HHMMSS.jpg；半成品、别的扩展名、非法时刻都不是截图"
        );
    }

    #[test]
    fn ids_cannot_escape_the_channel_directory() {
        let base = scratch("escape");
        let saved = save(
            &base,
            "../../etc",
            "..\\..\\x",
            at(2026, 12, 2, 10, 0, 0),
            b"x",
        )
        .unwrap();
        assert!(saved.path.starts_with(base.join("timed")));
        // `.` 与分隔符都不在白名单里，直接被滤掉：`../../etc` 只剩 `etc`。
        assert_eq!(
            saved.path,
            base.join("timed")
                .join("etc_x")
                .join("20261202")
                .join("100000.jpg")
        );
        assert!(load(&base, "../../etc", "..\\..\\x", "20261202100000")
            .unwrap()
            .is_some());
    }

    #[test]
    fn load_refuses_malformed_stamps() {
        let base = scratch("stamps");
        save(&base, DEV, CH, at(2026, 12, 2, 10, 0, 0), b"x").unwrap();
        // 12:00:00 真有一张：少一位 / 多一位的戳解析后可能正好落在它上面，也必须拒绝
        save(&base, DEV, CH, at(2026, 12, 2, 12, 0, 0), b"noon").unwrap();
        assert!(load(&base, DEV, CH, "20261202120000").unwrap().is_some());
        for bad in [
            "2026120212000",   // 少一位
            "202612021200000", // 多一位
            "20261202120x00",  // 不是数字
            "20261301120000",  // 13 月
            "20261202250000",  // 25 点
            "../..",
            "",
        ] {
            assert!(load(&base, DEV, CH, bad).unwrap().is_none(), "{bad:?}");
        }
        assert!(parse_stamp("../20261202/120000").is_none());
    }

    #[test]
    fn cleanup_removes_only_days_beyond_retention() {
        let base = scratch("cleanup");
        let today = day(2026, 12, 2);
        // 另一个通道：全部过期 → 通道目录整个删掉
        let other = "34020000001310000002";
        save(&base, DEV, CH, at(2026, 11, 1, 10, 0, 0), b"31-days-ago").unwrap();
        save(&base, DEV, CH, at(2026, 11, 2, 10, 0, 0), b"30-days-ago").unwrap();
        save(&base, DEV, CH, at(2026, 12, 2, 9, 0, 0), b"today").unwrap();
        save(
            &base,
            DEV,
            other,
            at(2026, 11, 1, 10, 0, 0),
            b"expired-channel",
        )
        .unwrap();
        // 通道目录里不是日期名的目录不动
        let channel = base.join("timed").join(format!("{DEV}_{CH}"));
        std::fs::create_dir_all(channel.join("misc")).unwrap();
        std::fs::write(channel.join("misc").join("keep.txt"), b"keep").unwrap();
        // 根下散落的文件也不动
        std::fs::write(base.join("timed").join("README"), b"not a dir").unwrap();

        let removed = delete_older_than(&base, today, 30).unwrap();
        assert_eq!(removed, 2, "只有 11-01 的两张被删");
        assert!(!channel.join("20261101").exists());
        assert!(channel.join("20261102").exists(), "保留期的最后一天留着");
        assert!(channel.join("20261202").exists(), "今天留着");
        assert!(channel.join("misc").exists(), "不是日期名的目录不动");
        assert!(base.join("timed").join("README").exists(), "根下的文件不动");
        assert!(
            !base.join("timed").join(format!("{DEV}_{other}")).exists(),
            "清空的通道目录一并删掉"
        );
    }

    /// 0 字节的文件（写到一半时进程退出）不算截图。
    #[test]
    fn an_empty_file_is_never_served() {
        let base = scratch("empty-file");
        let dir = base
            .join("timed")
            .join(format!("{DEV}_{CH}"))
            .join("20261202");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("100000.jpg"), b"").unwrap();
        assert!(load(&base, DEV, CH, "20261202100000").unwrap().is_none());
    }

    /// 通道目录下名字像日期的**文件**（不是目录）不该让清理报错，也不删。
    #[test]
    fn a_date_looking_file_does_not_break_cleanup() {
        let base = scratch("cleanup-file");
        let channel = base.join("timed").join(format!("{DEV}_{CH}"));
        std::fs::create_dir_all(&channel).unwrap();
        std::fs::write(channel.join("20261001"), b"not a directory").unwrap();
        assert_eq!(delete_older_than(&base, day(2026, 12, 2), 30).unwrap(), 0);
        assert!(channel.join("20261001").is_file());
    }

    #[test]
    fn cleanup_needs_a_real_date_directory_name() {
        let base = scratch("cleanup-names");
        let channel = base.join("timed").join(format!("{DEV}_{CH}"));
        std::fs::create_dir_all(channel.join("20261101x")).unwrap();
        std::fs::write(channel.join("20261101x").join("a.jpg"), b"a").unwrap();
        // 7 位的「日期」：解析器可能宽容地认成 2026-11-01，格式化回去对不上原名就不算
        std::fs::create_dir_all(channel.join("2026111")).unwrap();
        std::fs::write(channel.join("2026111").join("a.jpg"), b"a").unwrap();
        std::fs::create_dir_all(channel.join("not-a-date")).unwrap();
        assert_eq!(delete_older_than(&base, day(2026, 12, 2), 30).unwrap(), 0);
        assert!(channel.join("20261101x").exists());
        assert!(channel.join("2026111").exists());
        assert!(channel.join("not-a-date").exists());
    }

    #[test]
    fn cleanup_of_a_directory_that_was_never_created_is_not_an_error() {
        let base = scratch("cleanup-missing");
        assert_eq!(delete_older_than(&base, day(2026, 12, 2), 30).unwrap(), 0);
    }
}
