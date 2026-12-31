//! 结果类型（载体）× 内容分类（语义）两维筛选。
//!
//! 原来的 `category` 把「载体」和「语义」混成一个字段：一条讲外挂的文字帖
//! 因为配了张截图就被判成 `image`，一条 cos 视频被判成 `video`，用户点
//! 「视频」时既拿到外挂教程又拿到福利视频，点「游戏」时又混进外挂和素材。
//! 这里拆成两个独立维度，在查询时对候选做本地过滤（不改库、不重建索引）：
//!
//! - `kind`（类型）：`video` 视频 / `image` 图片 / `file` 文件（有体积且非视频图片）
//! - `topic`（内容）：`game_tool` 游戏辅助 / `game_asset` 游戏素材 / `adult` 18+
//!
//! 两个维度互不覆盖，可单独用也可组合（AND）。分类只依赖消息已有的
//! text / file_name / category 元数据，因此不需要迁移 SQLite。

/// 类型筛选别名 → 规范值。空串或未知值返回 None（不过滤）。
pub fn normalize_kind(s: &str) -> Option<&'static str> {
    match s.trim().to_ascii_lowercase().as_str() {
        "" => None,
        "video" | "视频" => Some("video"),
        "image" | "img" | "图片" => Some("image"),
        "file" | "文件" => Some("file"),
        _ => None,
    }
}

/// 内容分类筛选别名 → 规范值。空串或未知值返回 None（不过滤）。
pub fn normalize_topic(s: &str) -> Option<&'static str> {
    match s.trim().to_ascii_lowercase().as_str() {
        "" => None,
        "adult" | "18+" | "18" | "r18" | "nsfw" | "成人" | "18禁" => Some("adult"),
        "game_asset" | "asset" | "素材" | "游戏素材" => Some("game_asset"),
        "game_tool" | "tool" | "辅助" | "游戏辅助" | "外挂" => Some("game_tool"),
        _ => None,
    }
}

/// 从消息元数据得到载体类型：视频 / 图片 / 文件 / 空（纯文本、目录）。
pub fn kind_of(mime_class: &str, size: Option<i64>) -> &'static str {
    match mime_class {
        "video" => "video",
        "image" => "image",
        _ if size.unwrap_or(0) > 0 => "file",
        _ => "",
    }
}

/// 强辅助/外挂词：出现即判 game_tool（这些词基本不会出现在正常素材包里）。
const STRONG_TOOL: &[&str] = &[
    "外挂", "透视", "自瞄", "方框", "绘制", "内核", "解密", "驱动", "直装", "注入", "破解",
    "作弊", "雷达", "上帝视角", "内透", "过检测", "锁敌", "改文件", "子追", "偏移", "内存",
    "悬浮窗", "自签", "lsposed", "magisk", "开挂", "修改器", "金手指", "mod", "内购", "免root",
    "陀螺仪", "防掉框", "防卡框", "端口", "防封", "断点", "全图", "追踪", "野怪计时",
    "技能计时", "射线", "连点", "人机识别", "root", "脚本", "框架", "虚拟机", "算法", "防检测",
    "hook", "解密内核", "辅助内核", "设备标记", "解决设备", "防标记", "配置工具", "模块介绍",
];

/// 弱辅助词：常出现在美化包/卡密说明里，单独出现不足以判 game_tool。
const WEAK_TOOL: &[&str] = &["辅助", "卡密", "助手", "托管", "机器人", "防卡", "解封"];

/// 18+ 强信号词。
const ADULT_KW: &[&str] = &[
    "18+", "18禁", "r18", "nsfw", "成人", "色情", "福利姬", "自慰", "裸露", "裸体",
    "约炮", "约啪", "嫩穴", "喷水", "高潮", "做爱", "性爱", "巨乳", "私房", "写真",
    "cosplay", "cos", "porn", "hentai", "onlyfans", "涩", "白虎", "黑丝", "白丝",
    "少萝", "学生妹", "色色", "跳蛋", "抽插", "小穴", "白浆", "肉棒", "骚", "萝莉",
    "美腿", "足交", "裸聊", "黄片", "色图", "无码", "里番", "工口", "挑逗", "淫",
    "胸大", "大奶", "奶牛", "人妻", "女同", "床上", "口交", "母狗", "骚货", "反差",
    "露出", "走光", "丝袜", "擦边", "片名",
];

/// 游戏素材/美化相关词。
const ASSET_KW: &[&str] = &[
    "素材", "美化", "壁纸", "头像框", "头像", "立绘", "模型", "贴图", "换肤", "换装",
    "改模", "名片", "海报", "封面", "表情包", "语音包", "特效", "图标", "纹理", "原画",
    "皮肤包", "插画", "皮肤美化", "按键美化", "兵线美化", "红装美化", "卡面", "喷漆",
    "挂饰", "称号", "武器美化", "ui",
];

fn is_adult_category(cat: &str) -> bool {
    cat == "adult" || cat.ends_with("_adult")
}

/// 短 ASCII 词做边界匹配，避免 `cos` 命中 `cost`、`mod` 命中 `model`。
fn contains_kw(hay: &str, kw: &str) -> bool {
    let short_ascii = kw.is_ascii()
        && kw.len() <= 5
        && kw.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'_');
    if !short_ascii {
        return hay.contains(kw);
    }
    let bytes = hay.as_bytes();
    let mut start = 0;
    while let Some(pos) = hay[start..].find(kw) {
        let p = start + pos;
        let before_ok = p == 0 || !bytes[p - 1].is_ascii_alphanumeric();
        let end = p + kw.len();
        let after_ok = end >= bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        start = p + 1;
    }
    false
}

/// 给一条消息判定内容分类。
///
/// 优先级：强辅助词 > 18+ 信号 > 素材/美化 > 弱辅助词 > 其他。
/// 素材包常带「卡密」「辅助」等词（例如「纯公益无卡密，此辅助由网盘订阅」），
/// 所以这些弱词排在素材之后；真正的内核/驱动/解密仍归辅助。
pub fn classify_topic(text: &str, fname: &str, _category: &str) -> &'static str {
    let blob = format!("{} {}", text, fname).to_lowercase();
    if STRONG_TOOL.iter().any(|k| contains_kw(&blob, k)) {
        return "game_tool";
    }
    // 只信正文/文件名里的 18+ 词：库里 category 带 adult 的很多是时政/技术长文，
    // 采集端按频道归的类，不能当语义信号用。
    if ADULT_KW.iter().any(|k| contains_kw(&blob, k)) {
        return "adult";
    }
    if ASSET_KW.iter().any(|k| contains_kw(&blob, k)) {
        return "game_asset";
    }
    if WEAK_TOOL.iter().any(|k| contains_kw(&blob, k)) {
        return "game_tool";
    }
    "other"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_normalization_and_derivation() {
        assert_eq!(normalize_kind(""), None);
        assert_eq!(normalize_kind("视频"), Some("video"));
        assert_eq!(normalize_kind("image"), Some("image"));
        assert_eq!(normalize_kind("文件"), Some("file"));
        assert_eq!(normalize_kind("bogus"), None);
        assert_eq!(kind_of("video", Some(10)), "video");
        assert_eq!(kind_of("image", Some(10)), "image");
        assert_eq!(kind_of("archive", Some(10)), "file");
        assert_eq!(kind_of("other", None), "");
    }

    #[test]
    fn topic_normalization() {
        assert_eq!(normalize_topic("18+"), Some("adult"));
        assert_eq!(normalize_topic("游戏素材"), Some("game_asset"));
        assert_eq!(normalize_topic("game_tool"), Some("game_tool"));
        assert_eq!(normalize_topic("other"), None);
    }

    #[test]
    fn classify_priority_tool_over_adult_and_asset() {
        // 内核/解密 帖即使带「美化」「福利」也归辅助
        assert_eq!(
            classify_topic("#王者荣耀 #内核 #美化 公益福利 卡密", "", "game_adult"),
            "game_tool"
        );
        // 纯素材
        assert_eq!(
            classify_topic("王者荣耀 皮肤美化 头像框 壁纸 素材包", "skin.zip", "archive"),
            "game_asset"
        );
        // 素材包里的「卡密」「辅助」等弱词不抢走素材分类
        assert_eq!(
            classify_topic("纯公益 无卡密 *此辅助由网盘订阅自动更新", "王者皮肤美化.zip", "archive"),
            "game_asset"
        );
        assert_eq!(
            classify_topic("#无畏契约 #美化 武器/挂饰/卡面/称号/喷漆/头像框 公益卡密", "", "archive"),
            "game_asset"
        );
        // 18+
        assert_eq!(
            classify_topic("cos 写真 福利姬 黑丝", "a.jpg", "image"),
            "adult"
        );
        // category 带 adult 但正文无 18+ 信号：不算 18+（库里大量时政长文被归到该类）
        assert_eq!(classify_topic("关于镇压和手机安全性 局势 提醒", "", "adult"), "other");
        // 普通游戏帖里的「剧情」「福利」不算 18+
        assert_eq!(
            classify_topic("角色抽卡、阵容搭配、体验原著经典剧情", "", "ebook"),
            "other"
        );
        assert_eq!(classify_topic("福利吧 老虎机游戏试玩版", "", "game"), "other");
        // 其他
        assert_eq!(classify_topic("今天天气不错", "", "other"), "other");
    }

    #[test]
    fn short_ascii_keywords_respect_boundaries() {
        assert!(!contains_kw("costume model", "cos"));
        assert!(!contains_kw("model", "mod"));
        assert!(contains_kw("cos 写真", "cos"));
        assert!(contains_kw("a mod apk", "mod"));
        assert!(contains_kw("18+资源", "18+"));
    }
}
