use super::{CommitOps, InsertFailure, Readback, WriteState, commit_once};

/// 故障注入假操作：每一步的结果预先排好，调用顺序记下来断言。
struct Fake {
    calls: Vec<&'static str>,
    range: Option<Result<bool, &'static str>>,
    set_text: Option<Result<(), &'static str>>,
    readback: Option<Readback>,
    readback2: Option<Readback>,
    clear: Option<Result<(), &'static str>>,
    end: Option<Result<(), &'static str>>,
    insert: Option<Result<(), InsertFailure<&'static str>>>,
    move_to_end: Option<Result<(), &'static str>>,
}

impl Fake {
    fn new() -> Self {
        Self {
            calls: Vec::new(),
            range: Some(Ok(true)),
            set_text: Some(Ok(())),
            readback: None,
            readback2: None,
            clear: Some(Ok(())),
            end: Some(Ok(())),
            insert: Some(Ok(())),
            move_to_end: Some(Ok(())),
        }
    }

    fn insert_count(&self) -> usize {
        self.calls.iter().filter(|call| **call == "insert").count()
    }
}

impl CommitOps for Fake {
    type Error = &'static str;

    fn composition_range(&mut self) -> Result<bool, &'static str> {
        self.calls.push("range");
        self.range.take().unwrap_or(Ok(false))
    }

    fn set_text(&mut self, _text: &[u16]) -> Result<(), &'static str> {
        self.calls.push("set_text");
        self.set_text.take().unwrap_or(Ok(()))
    }

    fn read_range(&mut self, _max_units: usize) -> Readback {
        self.calls.push("read");
        self.readback
            .take()
            .or_else(|| self.readback2.take())
            .unwrap_or(Readback::Unavailable)
    }

    fn clear_range(&mut self) -> Result<(), &'static str> {
        self.calls.push("clear");
        self.clear.take().unwrap_or(Ok(()))
    }

    fn end_composition(&mut self) -> Result<(), &'static str> {
        self.calls.push("end");
        self.end.take().unwrap_or(Ok(()))
    }

    fn insert_at_selection(&mut self, _text: &[u16]) -> Result<(), InsertFailure<&'static str>> {
        self.calls.push("insert");
        self.insert.take().unwrap_or(Ok(()))
    }

    fn move_to_end(&mut self) -> Result<(), &'static str> {
        self.calls.push("move");
        self.move_to_end.take().unwrap_or(Ok(()))
    }
}

const TEXT: &[u16] = &[0x4f60]; // 你
const PREEDIT: &[u16] = &[b'n' as u16, b'i' as u16]; // ni

#[test]
fn set_text_ok_move_fails_never_inserts() {
    let mut fake = Fake::new();
    fake.move_to_end = Some(Err("move"));
    let report = commit_once(&mut fake, TEXT, PREEDIT);
    assert_eq!(fake.calls, ["range", "set_text", "move", "end"]);
    assert_eq!(fake.insert_count(), 0);
    assert_eq!(report.write_state, WriteState::AfterWrite);
    assert!(!report.insert_attempted);
    assert_eq!(report.nonfatal, ["move"]);
    assert_eq!(report.error, None);
}

#[test]
fn set_text_ok_end_fails_never_inserts() {
    let mut fake = Fake::new();
    fake.end = Some(Err("end"));
    let report = commit_once(&mut fake, TEXT, PREEDIT);
    assert_eq!(fake.calls, ["range", "set_text", "move", "end"]);
    assert_eq!(fake.insert_count(), 0);
    assert_eq!(report.write_state, WriteState::AfterWrite);
    assert_eq!(report.nonfatal, ["end"]);
    assert_eq!(report.error, None);
}

#[test]
fn get_range_fails_falls_back_to_insert_once() {
    let mut fake = Fake::new();
    fake.range = Some(Err("range"));
    let report = commit_once(&mut fake, TEXT, PREEDIT);
    assert_eq!(fake.calls, ["range", "end", "insert", "move"]);
    assert_eq!(fake.insert_count(), 1);
    assert_eq!(report.write_state, WriteState::AfterWrite);
    assert!(report.insert_attempted);
    assert_eq!(report.nonfatal, ["range"]);
    assert_eq!(report.error, None);
}

#[test]
fn set_text_fails_readback_preedit_falls_back_once() {
    let mut fake = Fake::new();
    fake.set_text = Some(Err("set_text"));
    fake.readback = Some(Readback::Exact(PREEDIT.to_vec()));
    let report = commit_once(&mut fake, TEXT, PREEDIT);
    assert_eq!(
        fake.calls,
        [
            "range", "set_text", "read", "clear", "move", "end", "insert", "move"
        ]
    );
    assert_eq!(fake.insert_count(), 1);
    assert_eq!(report.error, None);
}

#[test]
fn set_text_fails_readback_empty_falls_back_once() {
    // B12：宿主拒绝组句范围，拼音根本没进文档，范围是空的。
    let mut fake = Fake::new();
    fake.set_text = Some(Err("set_text"));
    fake.readback = Some(Readback::Exact(Vec::new()));
    let report = commit_once(&mut fake, TEXT, PREEDIT);
    assert_eq!(fake.insert_count(), 1);
    assert_eq!(report.error, None);
}

#[test]
fn set_text_fails_readback_commit_never_inserts() {
    let mut fake = Fake::new();
    fake.set_text = Some(Err("set_text"));
    fake.readback = Some(Readback::Exact(TEXT.to_vec()));
    let report = commit_once(&mut fake, TEXT, PREEDIT);
    assert_eq!(fake.calls, ["range", "set_text", "read", "move", "end"]);
    assert_eq!(fake.insert_count(), 0);
    assert_eq!(report.write_state, WriteState::AfterWrite);
    assert_eq!(report.nonfatal, ["set_text"]);
    assert_eq!(report.error, None);
}

#[test]
fn set_text_fails_readback_unavailable_is_uncertain() {
    let mut fake = Fake::new();
    fake.set_text = Some(Err("set_text"));
    fake.readback = Some(Readback::Unavailable);
    let report = commit_once(&mut fake, TEXT, PREEDIT);
    assert_eq!(fake.calls, ["range", "set_text", "read", "move", "end"]);
    assert_eq!(fake.insert_count(), 0);
    assert_eq!(report.write_state, WriteState::Uncertain);
    assert_eq!(report.error, Some("set_text"));
}

#[test]
fn set_text_fails_readback_partial_is_uncertain() {
    // 读回既不是旧拼音也不是已确认文本（如只写进去一半）：不许再写。
    let mut fake = Fake::new();
    fake.set_text = Some(Err("set_text"));
    fake.readback = Some(Readback::Exact(vec![b'n' as u16]));
    let report = commit_once(&mut fake, TEXT, PREEDIT);
    assert_eq!(fake.insert_count(), 0);
    assert!(!fake.calls.contains(&"clear"));
    assert_eq!(report.write_state, WriteState::Uncertain);
    assert_eq!(report.error, Some("set_text"));
}

#[test]
fn set_text_fails_readback_longer_is_uncertain() {
    let mut fake = Fake::new();
    fake.set_text = Some(Err("set_text"));
    fake.readback = Some(Readback::Longer);
    let report = commit_once(&mut fake, TEXT, PREEDIT);
    assert_eq!(fake.insert_count(), 0);
    assert_eq!(report.write_state, WriteState::Uncertain);
    assert_eq!(report.error, Some("set_text"));
}

#[test]
fn clear_or_end_fails_before_write_still_inserts_once() {
    // B12 宿主拒绝组句范围写入时清拼音 / 结束组句也可能失败，
    // 已证明文本不在文档里，不能因此丢掉上屏。
    for (clear, end) in [(Err("clear"), Ok(())), (Ok(()), Err("end"))] {
        let mut fake = Fake::new();
        fake.set_text = Some(Err("set_text"));
        fake.readback = Some(Readback::Exact(Vec::new()));
        fake.clear = Some(clear);
        fake.end = Some(end);
        let report = commit_once(&mut fake, TEXT, PREEDIT);
        assert_eq!(fake.insert_count(), 1);
        assert_eq!(report.error, None);
        assert_eq!(report.nonfatal.len(), 2);
    }
}

#[test]
fn fallback_insert_uncertain_never_retries() {
    let mut fake = Fake::new();
    fake.set_text = Some(Err("set_text"));
    fake.readback = Some(Readback::Exact(PREEDIT.to_vec()));
    fake.insert = Some(Err(InsertFailure::Uncertain("insert")));
    let report = commit_once(&mut fake, TEXT, PREEDIT);
    assert_eq!(fake.insert_count(), 1);
    assert_eq!(report.write_state, WriteState::Uncertain);
    assert_eq!(report.error, Some("insert"));
}

#[test]
fn insert_uncertain_without_composition_never_retries() {
    let mut fake = Fake::new();
    fake.range = Some(Ok(false));
    fake.insert = Some(Err(InsertFailure::Uncertain("insert")));
    let report = commit_once(&mut fake, TEXT, PREEDIT);
    assert_eq!(fake.calls, ["range", "insert"]);
    assert_eq!(report.write_state, WriteState::Uncertain);
    assert_eq!(report.error, Some("insert"));
}

#[test]
fn insert_before_write_failure_is_reported_as_before_write() {
    let mut fake = Fake::new();
    fake.range = Some(Ok(false));
    fake.insert = Some(Err(InsertFailure::BeforeWrite("cast")));
    let report = commit_once(&mut fake, TEXT, PREEDIT);
    assert_eq!(fake.calls, ["range", "insert"]);
    assert_eq!(report.write_state, WriteState::BeforeWrite);
    assert_eq!(report.error, Some("cast"));
}

#[test]
fn insert_ok_move_fails_is_committed_once() {
    let mut fake = Fake::new();
    fake.range = Some(Ok(false));
    fake.move_to_end = Some(Err("move"));
    let report = commit_once(&mut fake, TEXT, PREEDIT);
    assert_eq!(fake.calls, ["range", "insert", "move"]);
    assert_eq!(fake.insert_count(), 1);
    assert_eq!(report.write_state, WriteState::AfterWrite);
    assert_eq!(report.nonfatal, ["move"]);
    assert_eq!(report.error, None);
}

#[test]
fn empty_commit_clear_fails_never_inserts() {
    let mut fake = Fake::new();
    fake.set_text = Some(Err("set_text"));
    fake.readback = Some(Readback::Exact(PREEDIT.to_vec()));
    fake.clear = Some(Err("clear"));
    let report = commit_once(&mut fake, &[], PREEDIT);
    assert_eq!(fake.insert_count(), 0);
    assert_eq!(report.write_state, WriteState::BeforeWrite);
    assert_eq!(report.error, Some("clear"));
}

#[test]
fn empty_commit_already_empty_never_inserts() {
    let mut fake = Fake::new();
    fake.set_text = Some(Err("set_text"));
    fake.readback = Some(Readback::Exact(Vec::new()));
    let report = commit_once(&mut fake, &[], PREEDIT);
    assert_eq!(fake.calls, ["range", "set_text", "read", "move", "end"]);
    assert_eq!(fake.insert_count(), 0);
    assert_eq!(report.write_state, WriteState::AfterWrite);
    assert_eq!(report.error, None);
}

#[test]
fn commit_equal_to_preedit_readback_never_inserts() {
    // 英文上屏与拼音同形：读回同形文本已在文档里，结束组句即上屏一次。
    let mut fake = Fake::new();
    fake.set_text = Some(Err("set_text"));
    fake.readback = Some(Readback::Exact(PREEDIT.to_vec()));
    let report = commit_once(&mut fake, PREEDIT, PREEDIT);
    assert_eq!(fake.insert_count(), 0);
    assert!(!fake.calls.contains(&"clear"));
    assert_eq!(report.write_state, WriteState::AfterWrite);
    assert_eq!(report.error, None);
}

#[test]
fn empty_commit_without_composition_never_inserts() {
    // 空上屏 + 没组句：不许空插入（InsertTextAtSelection 空串会删用户选区）。
    let mut fake = Fake::new();
    fake.range = Some(Ok(false));
    let report = commit_once(&mut fake, &[], PREEDIT);
    assert_eq!(fake.calls, ["range"]);
    assert_eq!(fake.insert_count(), 0);
    assert!(!report.insert_attempted);
    assert_eq!(report.write_state, WriteState::BeforeWrite);
    assert_eq!(report.error, None);
}

#[test]
fn get_range_fails_empty_commit_never_inserts() {
    let mut fake = Fake::new();
    fake.range = Some(Err("range"));
    let report = commit_once(&mut fake, &[], PREEDIT);
    assert_eq!(fake.calls, ["range", "end"]);
    assert_eq!(fake.insert_count(), 0);
    assert_eq!(report.write_state, WriteState::BeforeWrite);
    assert_eq!(report.error, Some("range"));
}

#[test]
fn clear_fails_and_preedit_still_there_never_inserts() {
    // B12/B17：旧拼音在文档里、清不掉、复读仍是拼音时插入会
    // 留下「拼音 + 上屏文本」；宁可报错不插入、不重复。
    let mut fake = Fake::new();
    fake.set_text = Some(Err("set_text"));
    fake.readback = Some(Readback::Exact(PREEDIT.to_vec()));
    fake.clear = Some(Err("clear"));
    fake.readback2 = Some(Readback::Exact(PREEDIT.to_vec()));
    let report = commit_once(&mut fake, TEXT, PREEDIT);
    assert_eq!(
        fake.calls,
        ["range", "set_text", "read", "clear", "read", "move", "end"]
    );
    assert_eq!(fake.insert_count(), 0);
    assert_eq!(report.write_state, WriteState::BeforeWrite);
    assert_eq!(report.error, Some("clear"));
}

#[test]
fn clear_fails_but_reread_empty_inserts_once() {
    // 清报错但复读已空（宿主实际清了）：残留不存在，正常插入一次。
    let mut fake = Fake::new();
    fake.set_text = Some(Err("set_text"));
    fake.readback = Some(Readback::Exact(PREEDIT.to_vec()));
    fake.clear = Some(Err("clear"));
    fake.readback2 = Some(Readback::Exact(Vec::new()));
    let report = commit_once(&mut fake, TEXT, PREEDIT);
    assert_eq!(fake.insert_count(), 1);
    assert_eq!(report.write_state, WriteState::AfterWrite);
    assert_eq!(report.error, None);
}

#[test]
fn clear_fails_and_reread_is_commit_never_inserts() {
    let mut fake = Fake::new();
    fake.set_text = Some(Err("set_text"));
    fake.readback = Some(Readback::Exact(PREEDIT.to_vec()));
    fake.clear = Some(Err("clear"));
    fake.readback2 = Some(Readback::Exact(TEXT.to_vec()));
    let report = commit_once(&mut fake, TEXT, PREEDIT);
    assert_eq!(fake.insert_count(), 0);
    assert_eq!(report.write_state, WriteState::AfterWrite);
    assert_eq!(report.error, None);
}

#[test]
fn clear_fails_and_reread_unavailable_is_uncertain() {
    let mut fake = Fake::new();
    fake.set_text = Some(Err("set_text"));
    fake.readback = Some(Readback::Exact(PREEDIT.to_vec()));
    fake.clear = Some(Err("clear"));
    fake.readback2 = Some(Readback::Unavailable);
    let report = commit_once(&mut fake, TEXT, PREEDIT);
    assert_eq!(fake.insert_count(), 0);
    assert_eq!(report.write_state, WriteState::Uncertain);
    assert_eq!(report.error, Some("clear"));
}

#[test]
fn empty_commit_clear_fails_but_reread_empty_is_clean() {
    // 空上屏清组句：清报错但复读已空，实际清掉了，不误报错误、不插入。
    let mut fake = Fake::new();
    fake.set_text = Some(Err("set_text"));
    fake.readback = Some(Readback::Exact(PREEDIT.to_vec()));
    fake.clear = Some(Err("clear"));
    fake.readback2 = Some(Readback::Exact(Vec::new()));
    let report = commit_once(&mut fake, &[], PREEDIT);
    assert_eq!(fake.insert_count(), 0);
    assert_eq!(report.write_state, WriteState::BeforeWrite);
    assert_eq!(report.error, None);
}
