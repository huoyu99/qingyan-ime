//! 上屏的单次提交状态机（B12/B17）：同一段已确认文本只写进文档一次。
//!
//! COM 调用在父模块的 `TsfCommitOps` 里，这里只按写入状态决定下一步，
//! 这样每个失败点都能用假操作做故障注入测试，不需要真 TSF 宿主。
//!
//! 三种写入状态：
//! - 写入前：还没写，或 `SetText` 报错但读回组句范围证明仍是旧拼音 / 为空，
//!   已确认文本不在文档里，可以清掉残留组句后退回选区插入一次（B12）；
//! - 写入后：`SetText` / 选区插入已成功，或 `SetText` 报错但读回正是已确认文本，
//!   之后移光标 / 结束组句失败都只记非致命错误，绝不再插入一次；
//! - 不确定：`SetText` 报错且读回对不上旧拼音也对不上已确认文本（部分写入、
//!   读不到、范围更长），或选区插入本身报错。无法证明文本不在文档里时
//!   宁可报错交上层记日志，也不冒重复上屏的风险二次写入。

/// 已确认文本相对文档的写入状态，决定能不能退回选区插入。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WriteState {
    /// 已确认文本确定不在文档里，允许选区插入。
    BeforeWrite,
    /// 已确认文本已经在文档里，禁止再写。
    AfterWrite,
    /// 写没写进去无法证明，禁止再写。
    Uncertain,
}

/// `SetText` 报错后读回组句范围的结果。
pub(super) enum Readback {
    /// 范围里的确切文本（UTF-16 单元）。
    Exact(Vec<u16>),
    /// 范围比已确认文本和旧拼音都长，对不上任何一种预期。
    Longer,
    /// 宿主不给读 / 读失败，无法核对。
    Unavailable,
}

/// 选区插入的失败要分清是写之前就没成，还是可能已经写进去了。
pub(super) enum InsertFailure<E> {
    /// 还没碰文档就失败（如上下文不支持 `ITfInsertAtSelection`）。
    BeforeWrite(E),
    /// 插入调用本身报错，文本可能已经进文档。
    Uncertain(E),
}

/// 状态机需要的文档操作。实现方负责真正的 COM 调用与本地组句句柄清理：
/// `end_composition` 无论成败都必须清掉本地句柄，防止失败后又拿旧组句范围覆写。
pub(super) trait CommitOps {
    type Error;

    /// 有组句时取其范围并返回 `true`，没组句返回 `false`；
    /// 取范围失败是写入前失败（还没尝试写已确认文本）。
    fn composition_range(&mut self) -> Result<bool, Self::Error>;
    /// 把组句范围替换成 `text`。
    fn set_text(&mut self, text: &[u16]) -> Result<(), Self::Error>;
    /// 读回组句范围，最多核对 `max_units` 个单元；更长报 [`Readback::Longer`]。
    fn read_range(&mut self, max_units: usize) -> Readback;
    /// 清空组句范围（只在已证明写入前时调用，绝不清已上屏文本）。
    fn clear_range(&mut self) -> Result<(), Self::Error>;
    /// 结束组句（不清文本），成败都清本地句柄。
    fn end_composition(&mut self) -> Result<(), Self::Error>;
    /// 在选区插入 `text`，成功后范围供 `move_to_end` 用。
    fn insert_at_selection(&mut self, text: &[u16]) -> Result<(), InsertFailure<Self::Error>>;
    /// 把选区移到当前范围末尾。
    fn move_to_end(&mut self) -> Result<(), Self::Error>;
}

/// 一次提交的结果：`error` 为空表示文本已恰好写一次，
/// `nonfatal` 是写入后 / 清理阶段失败但不影响单次提交的错误，供上层记日志。
pub(super) struct CommitReport<E> {
    pub(super) write_state: WriteState,
    pub(super) insert_attempted: bool,
    pub(super) nonfatal: Vec<E>,
    pub(super) error: Option<E>,
}

fn report<E>(
    write_state: WriteState,
    insert_attempted: bool,
    nonfatal: Vec<E>,
    error: Option<E>,
) -> CommitReport<E> {
    CommitReport {
        write_state,
        insert_attempted,
        nonfatal,
        error,
    }
}

/// 移光标 + 结束组句，失败都收进 `nonfatal`：这两步都在文本写入判定之后，
/// 失败不能成为再写一次的理由。
fn move_and_end<O: CommitOps>(ops: &mut O, nonfatal: &mut Vec<O::Error>) {
    if let Err(error) = ops.move_to_end() {
        nonfatal.push(error);
    }
    if let Err(error) = ops.end_composition() {
        nonfatal.push(error);
    }
}

/// 选区插入这条路：插入成功后移光标失败仍算已上屏；
/// 插入报错按不确定处理，绝不重试。
fn insert_once<O: CommitOps>(
    ops: &mut O,
    text: &[u16],
    mut nonfatal: Vec<O::Error>,
) -> CommitReport<O::Error> {
    match ops.insert_at_selection(text) {
        Ok(()) => {
            if let Err(error) = ops.move_to_end() {
                nonfatal.push(error);
            }
            report(WriteState::AfterWrite, true, nonfatal, None)
        }
        Err(InsertFailure::BeforeWrite(error)) => {
            report(WriteState::BeforeWrite, true, nonfatal, Some(error))
        }
        Err(InsertFailure::Uncertain(error)) => {
            report(WriteState::Uncertain, true, nonfatal, Some(error))
        }
    }
}

/// 把 `text` 上屏一次。`preedit` 是组句范围里原应有的拼音，
/// 只在 `SetText` 报错时用来核对读回结果是不是「还没写」。
pub(super) fn commit_once<O: CommitOps>(
    ops: &mut O,
    text: &[u16],
    preedit: &[u16],
) -> CommitReport<O::Error> {
    let has_composition = match ops.composition_range() {
        Ok(has_composition) => has_composition,
        Err(error) => {
            // 取不到组句范围：已确认文本还没写。先结束残留组句（不清文本，
            // 范围都取不到也清不了），再退回选区插入；空文本插入帮不上忙，
            // 直接报错，别拿空插入去动用户选区。
            let mut nonfatal = Vec::new();
            if let Err(end_error) = ops.end_composition() {
                nonfatal.push(end_error);
            }
            if text.is_empty() {
                return report(WriteState::BeforeWrite, false, nonfatal, Some(error));
            }
            nonfatal.push(error);
            return insert_once(ops, text, nonfatal);
        }
    };
    if !has_composition {
        if text.is_empty() {
            // 空上屏且没组句可清：无事可做。绝不拿空串去
            // InsertTextAtSelection，那会把用户当前选区替换成空、删掉选中文本。
            return report(WriteState::BeforeWrite, false, Vec::new(), None);
        }
        return insert_once(ops, text, Vec::new());
    }
    match ops.set_text(text) {
        Ok(()) => {
            // 已写入：移光标 / 结束组句失败只记非致命，绝不进 insert fallback，
            // 也不清范围（清掉的就是刚上屏的文本）。
            let mut nonfatal = Vec::new();
            move_and_end(ops, &mut nonfatal);
            report(WriteState::AfterWrite, false, nonfatal, None)
        }
        Err(set_error) => {
            let max_units = text.len().max(preedit.len());
            match ops.read_range(max_units) {
                Readback::Exact(units) if units == text => {
                    // 报错但文本已在文档里：按写入后处理，不再插入。
                    let mut nonfatal = vec![set_error];
                    move_and_end(ops, &mut nonfatal);
                    report(WriteState::AfterWrite, false, nonfatal, None)
                }
                Readback::Exact(units) if units == preedit || units.is_empty() => {
                    // 证明还没写：清残留拼音后选区插入一次。
                    // 读回为空（拼音没进文档）时清 / 结束失败无残留，
                    // 不挡上屏；读回是旧拼音且清失败时必须复读确认：
                    // 拼音还在就绝不插入，否则残留拼音 + 上屏文本
                    // 并存（B12/B17 旧组句未能清除的选区插入边界）。
                    let residual_possible = !units.is_empty();
                    let mut clear_result = ops.clear_range();
                    if residual_possible && clear_result.is_err() {
                        match ops.read_range(max_units) {
                            // 复读已空：宿主实际清了，清算成功
                            // （空上屏时下面不再误报 clear 错误）。
                            Readback::Exact(after) if after.is_empty() => clear_result = Ok(()),
                            Readback::Exact(after) if after == text => {
                                let mut nonfatal = vec![set_error];
                                move_and_end(ops, &mut nonfatal);
                                return report(WriteState::AfterWrite, false, nonfatal, None);
                            }
                            Readback::Exact(after) if after == preedit => {
                                let mut nonfatal = vec![set_error];
                                move_and_end(ops, &mut nonfatal);
                                let Err(clear_error) = clear_result else {
                                    unreachable!("clear failed above")
                                };
                                return report(
                                    WriteState::BeforeWrite,
                                    false,
                                    nonfatal,
                                    Some(clear_error),
                                );
                            }
                            Readback::Exact(_) | Readback::Longer | Readback::Unavailable
                                if text.is_empty() =>
                            {
                                // 空上屏没有可重复插入的文本：复读
                                // 对不上 / 不可用也只是清组句失败，
                                // 按 BeforeWrite 报 clear 错误，不是不确定。
                                let mut nonfatal = vec![set_error];
                                move_and_end(ops, &mut nonfatal);
                                let Err(clear_error) = clear_result else {
                                    unreachable!("clear failed above")
                                };
                                return report(
                                    WriteState::BeforeWrite,
                                    false,
                                    nonfatal,
                                    Some(clear_error),
                                );
                            }
                            Readback::Exact(_) | Readback::Longer | Readback::Unavailable => {
                                let mut nonfatal = vec![set_error];
                                move_and_end(ops, &mut nonfatal);
                                let Err(clear_error) = clear_result else {
                                    unreachable!("clear failed above")
                                };
                                return report(
                                    WriteState::Uncertain,
                                    false,
                                    nonfatal,
                                    Some(clear_error),
                                );
                            }
                        }
                    }
                    let mut nonfatal = vec![set_error];
                    move_and_end(ops, &mut nonfatal);
                    if text.is_empty() {
                        // 空上屏就是清组句，插入空串帮不上忙；
                        // 清不掉就如实报错。
                        return match clear_result {
                            Ok(()) => report(WriteState::BeforeWrite, false, nonfatal, None),
                            Err(clear_error) => {
                                report(WriteState::BeforeWrite, false, nonfatal, Some(clear_error))
                            }
                        };
                    }
                    if let Err(clear_error) = clear_result {
                        nonfatal.push(clear_error);
                    }
                    insert_once(ops, text, nonfatal)
                }
                Readback::Exact(_) | Readback::Longer | Readback::Unavailable => {
                    // 不确定：不清范围（可能清掉已上屏文本）、不插入，
                    // 只移光标 + 结束组句防旧范围被复用，报错交上层记日志。
                    let mut nonfatal = Vec::new();
                    move_and_end(ops, &mut nonfatal);
                    report(WriteState::Uncertain, false, nonfatal, Some(set_error))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
