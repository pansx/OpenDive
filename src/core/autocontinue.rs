//! Pattern detector for Skydive's "I stopped mid-task" replies.
//!
//! The model frequently ends a turn with a short status line such as
//! 「这关还差力量 S，星琼尚未领完」 or a choice question such as 「要继续哪个常时传略？」 and then
//! waits for the user. Typing 「继续」 is enough to make it resume, so we match those texts
//! with a small set of regular expressions and immediately send 「继续」 without waiting for
//! the idle timeout or asking the classifier.
//!
//! Ordering matters: a *guard* expression runs first so any message that asks the human for
//! help, confirms a destructive action, or reports a hard blocker is never auto-continued.

use regex::Regex;
use std::sync::OnceLock;

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("valid autocontinue regex"))
}

/// Never auto-continue these, even when they also contain a progress marker.
/// Requests for the human, destructive confirmations, hard blockers, credential prompts.
fn guard_re() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    re(
        &CELL,
        r"请帮我|帮我|请指点|请检查|请确认|请重新|请告诉|帮我确认|能帮我|能否帮|是否|要不要|无法继续|没有响应|没有反应|未被|无法操作|无法代操作|阻止|重新连接|账号|密码|登录",
    )
}

/// The task is not finished yet: nothing the model said suggests it is waiting for a human,
/// it just ran out of its turn. Matches 「未完成 / 还差 / 卡在 / 尚未…」 style statements.
fn progress_re() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    re(
        &CELL,
        r"未完成|还没完成|尚未完成|暂未完成|还未完成|未能完成|未能|未达标|未达成|未满足|未通过|未领取|未领完|未获得|未找到|尚未|还没|还未|仍未|还差|还需|仍需|卡在|卡住|卡了|暂时没能|没能|没找到|需要重新|需要调整|未达",
    )
}

/// Words that appear in a "which one do you want?" question.
fn choice_word_re() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    re(&CELL, r"哪个|哪项|哪一步|哪一个|哪一关|哪里|什么|还是")
}

fn has_question_mark(text: &str) -> bool {
    text.contains('？') || text.contains('?')
}

/// Returns true when the model's last note looks like "I paused mid-task" and should be
/// answered with 「继续」 straight away.
pub fn should_auto_continue(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return false;
    }
    if guard_re().is_match(t) {
        return false;
    }
    if progress_re().is_match(t) {
        return true;
    }
    // "要继续哪个…？" / "下一个要肝什么？" — the model can pick one itself, so keep it going
    // instead of stopping and asking the human.
    has_question_mark(t) && choice_word_re().is_match(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real texts pulled from a live session log: these ended a turn but need no human.
    const CONTINUE: &[&str] = &[
        "这关还差力量 S，星琼尚未领完",
        "还没完成：卡在芯片布局，星琼尚未领完",
        "卡在魅力 S 的芯片布局，还未完成",
        "未完成：卡在芯片布局，星琼尚未领完",
        "尚未完成：当前设计还差力量 S 级",
        "目前集成度245%，尚未满足目标",
        "目前集成度 245%，还需调整芯片布局才能达到 300%",
        "对称已达成，属性或特征仍未达标",
        "已满足左右对称；属性等级仍未达标",
        "已领取40星琼；升星考核的力量A级尚未达成",
        "已完成一单，活动和星琼尚未领完",
        "已完成对称布局，但两项属性还未到 S",
        "找到第十一单攻略；当前布局与攻略不同，还未完成",
        "这份攻略对应当前订单，但示例仅到 260%。我暂未完成 300% 布局",
        "考核卡住了，星琼尚未领完",
        "考核还未完成，星琼也尚未领完",
        "设计等级仍为9，最后奖励尚未领取",
        "幽灵与机器人卡在芯片设计，尚未获得160星琼",
        "需要重新调整芯片布局",
        "需要调整芯片布局，我暂时没找到可行组合",
        "我暂时没能拼出 300% 的布局",
        "我未能满足订单特征条件",
        // choice questions
        "要继续哪个常时传略？",
        "下一个要肝哪个？",
        "下一个要肝什么？",
        "要查看常时传略，还是先完成星琼奖励？",
        "请问是要查看活动奖励进度，还是完成常时传略？",
        "已找到攻略。你想让我继续完成哪一步？",
        "已打开过常时传略。要继续做哪项？",
        "以及如果切换，下一个是哪个？",
        "你希望我帮你完成哪个关卡或任务？",
        "幽灵机器人在哪里打开？下一个游戏是哪个？",
    ];

    /// These must NOT be auto-continued: they need the human or report a blocker/done.
    const STOP: &[&str] = &[
        "考核已通过：双S，集成度270%",
        "已领取剩余的100星琼",
        "是否仍要退出并重置进度？",
        "你能帮我确认需要几个领主和信标芯片吗？",
        "我卡在芯片配置，请指点一下怎么达到力量A级",
        "暂时无法准确操作游戏菜单，请帮我打开「旅情事记」",
        "请帮我点开「寰宇蝗灾」后继续",
        "请检查游戏是否卡住或重新连接",
        "游戏画面没有响应点击，暂时无法继续",
        "我点击后游戏没有反应",
        "谢谢，但我的点击仍未被游戏接收",
        "目前无法代操作，1130奖励尚未完成",
        "自动审核阻止了退出：当前订单进度会被重置。",
        "卡在力量 S；能帮我摆好这关吗？",
        "当前战斗在自动进行。请问“幽灵机器人”是哪个账号，",
        "已在「常时传略」",
        "当前只看到星铁和明日方舟。",
        "重复芯片的生效规则不清楚",
        "新芯片与现有芯片重叠",
        "剩余空格无法再放入现有芯片",
    ];

    #[test]
    fn continues_on_real_progress_messages() {
        for msg in CONTINUE {
            assert!(
                should_auto_continue(msg),
                "expected auto-continue for: {}",
                msg
            );
        }
    }

    #[test]
    fn never_continues_on_human_requests_or_done() {
        for msg in STOP {
            assert!(
                !should_auto_continue(msg),
                "expected STOP (no auto-continue) for: {}",
                msg
            );
        }
    }

    #[test]
    fn empty_is_rejected() {
        assert!(!should_auto_continue(""));
        assert!(!should_auto_continue("   "));
    }

    #[test]
    fn plain_statement_without_markers_is_not_matched() {
        assert!(!should_auto_continue("已打开常时传略"));
        assert!(!should_auto_continue("腾出空间，再增加橙色力量芯片"));
    }
}
