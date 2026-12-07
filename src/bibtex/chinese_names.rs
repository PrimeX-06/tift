//! Conservative recognition of literal Chinese personal names in BibTeX lists.
use super::cleanup;
use pinyin::ToPinyin;

pub(super) fn name_field(field: &str) -> bool {
    [
        "author",
        "editor",
        "translator",
        "bookauthor",
        "sortname",
        "shortauthor",
    ]
    .iter()
    .any(|name| field.eq_ignore_ascii_case(name))
}

// Surname spellings adapted from CC-CEDICT (MDBG, 2026-12-06), supplemented
// with traditional family names. The dictionary-derived data is licensed under
// CC BY-SA 4.0: https://creativecommons.org/licenses/by-sa/4.0/
// https://www.mdbg.net/chinese/dictionary?page=cc-cedict
const COMPOUND: &[&str] = &[
    "乌拉那拉",
    "叶赫那拉",
    "愛新覺羅",
    "烏拉那拉",
    "爱新觉罗",
    "葉赫那拉",
    "輝發那拉",
    "辉发那拉",
    "侯莫陈",
    "侯莫陳",
    "步六孤",
    "瓜尔佳",
    "瓜爾佳",
    "破六韓",
    "破六韩",
    "破落那",
    "索綽羅",
    "索绰罗",
    "舒穆祿",
    "舒穆禄",
    "赫舍里",
    "鈕祜祿",
    "钮祜禄",
    "万俟",
    "上官",
    "东方",
    "东郭",
    "东门",
    "乌雅",
    "乐正",
    "令狐",
    "仲孙",
    "仲孫",
    "佟佳",
    "公上",
    "公乘",
    "公仪",
    "公仲",
    "公伯",
    "公儀",
    "公冶",
    "公叔",
    "公坚",
    "公堅",
    "公夏",
    "公孙",
    "公孫",
    "公戶",
    "公户",
    "公明",
    "公玉",
    "公皙",
    "公羊",
    "公良",
    "公西",
    "南宫",
    "南宮",
    "南榮",
    "南荣",
    "南郭",
    "南門",
    "南门",
    "叔孙",
    "叔孫",
    "叱利",
    "叱干",
    "叱幹",
    "叱石",
    "叱罗",
    "叱羅",
    "司寇",
    "司徒",
    "司空",
    "司馬",
    "司马",
    "呼延",
    "塗欽",
    "壤駟",
    "壤驷",
    "夏侯",
    "大庭",
    "太公",
    "太叔",
    "太史",
    "夹谷",
    "夾谷",
    "子书",
    "子書",
    "子桑",
    "子車",
    "子车",
    "宇文",
    "完顏",
    "完颜",
    "宗政",
    "宰父",
    "富察",
    "尉迟",
    "尉遲",
    "左丘",
    "巫馬",
    "巫马",
    "微生",
    "慕容",
    "拓拔",
    "拓跋",
    "斛律",
    "斛斯",
    "東方",
    "東郭",
    "東門",
    "梁丘",
    "樂正",
    "欧阳",
    "歐陽",
    "段干",
    "汝鄢",
    "涂钦",
    "淳于",
    "漆雕",
    "澹台",
    "澹臺",
    "濮阳",
    "濮陽",
    "烏雅",
    "独孤",
    "獨孤",
    "申屠",
    "百里",
    "皇甫",
    "穀梁",
    "端木",
    "第五",
    "紇骨",
    "納蘭",
    "纥骨",
    "纳兰",
    "羊舌",
    "耶律",
    "聞人",
    "萬俟",
    "西門",
    "西门",
    "諸葛",
    "诸葛",
    "谷梁",
    "賀拔",
    "賀樓",
    "賀若",
    "賀蘭",
    "贺兰",
    "贺拔",
    "贺楼",
    "贺若",
    "赫连",
    "赫連",
    "軒轅",
    "轩辕",
    "达奚",
    "達奚",
    "那拉",
    "鍾離",
    "鐘離",
    "钟离",
    "長孫",
    "长孙",
    "閭丘",
    "闻人",
    "闾丘",
    "顓孫",
    "颛孙",
    "馬佳",
    "马佳",
    "鮮于",
    "鲜于",
];
const SINGLE: &str = concat!(
    "丁万三丑世丘业东严中丰么义乌乐乔乘乜也习乾于云亓井亢京亶仇仈仉从付仰仲仵任伊伍伏休伭佉何佘余佚佟佫佳侯侴俞修倪",
    "偃傅傕储傿僖僚儲兀元兆兌兑党全兰关兴冀冉冒农冠冬冮冯冷冼凌凤凯凱刀刁刑刘別利别剪劉力加劭励劳勞勵勾包匡匮匱区區",
    "华卓单南卜卞卢卫卬印危卲厉厍厙原厲双古召台史叶司吉后向吕吳吴吾呂呙周和咸咼哙唐商啮喬單喻嘉噲嚴园国國園土坊坐堃",
    "堯堵墨士壴壽夏夔奂奄奐奚奭妁妘妫姒委姚姜姞姣姬娄娲婁媧媯嫘嫪嬴孔孙孟季孫孺宁安宋宓宗官宛宜宣室宦宫宮宰容宽宿密",
    "寇富寧寪寬寿封尉尚尤尧尨尹居屈展屠山岐岑岳崇崔嵇嶽巢左巩巫巴帅师帙帥師席常干平年幸幺广庄庐应庞庱康庾廉廖廣廬延",
    "弓弘张張強强归录彤彭律徐徒從微忽怀怕恆恒恪恽惠惲慎應懷戈戎成戚戢戴房扁扆扈扬扶承拓挚揚揭搖摇摯撖支敖教敫敻文新",
    "方於施时昊昌明易昔昝春晁時晉晋晏晟景暨暴曲曹曾朐木朱朴机权李杜杞束杨杭東松林枚枪柏查柯柳柴栗栾桂桑桓梁梅棸楀楊",
    "楚業楼榮槍樂樊樓樛樸機檀權欒欧欽歐步武歸殳殴段殷毆毋毕毛民水江池汤汪汲沇沈沓沙泠波洙洛洪济浦海涂涓淖清渠温渫港",
    "游湛湯湳溥溫滑滕满滿潁潘潞潭澄澧澹濟濮火炅炔炤烏焦熊燕燮爨爰牛牟牧狄王环班琮瑤瑶璩環瓮甄甕甘甪田申甸畢番疏白百",
    "皇皦皮益盖盚盛盧盱直盵相眭睢瞫瞿矍矫矯石礼祁祖祝祢祭祿禄福禢禤禮禰禹离秉秋秦程稽穆穰窦竇立章童竺符笪策筦管篯籀",
    "籍籛米粟糗糜紀紅紆納索紹終經維緱繁繆繒纡红纪纳终绍经维缑缪缯罗羅羊羋羌義羲羿翁習翟翦翰翼耍耏耿聂聞聶肃肅肖肜胡",
    "胥能臣臧臾興舍舒艾芈芮花苌苍苏苑苗苟苴范茅茹荀荆荊荣莊莘莫菑華萇萧萨萬葉葛董蒉蒋蒙蒲蒼蓋蓝蓟蓬蔌蔚蔡蔣蔺蕑蕢蕭",
    "薄薊薛薩薳藇藉藍藺蘇蘧蘭虞虢蚩蜎蟜衙衛衡袁袟裘裨裴褚襄覃觀观角解訇計訚許訾詹誾談諫諶諸謂謝譙譚计许诸谈谌谏谓谢",
    "谭谯谷豐貝貢費賀賁賈賴贝贡贲费贺贾赖赫赵趙路蹇車軋軒軤车轧轩轷辛辜農边达过还连迟适逄通連逯遇過達適遲遴遹還邊邓",
    "邘邝邢那邨邬邰邱邲邳邴邵邸邹邺邽邾郁郄郅郈郊郎郐郑郕郗郜郝郤郦郭郯都鄂鄅鄐鄒鄔鄘鄚鄢鄦鄧鄩鄫鄭鄴鄶鄹鄺酆酈里金",
    "釧鈄鈕銚錄錢錯鍾鐔鐘鐵鐸鑢钏钟钦钭钮钱铁铎铫错镡門閃閆閎閔閻闉闕關闞门闪闫闳闵闻阎阙阚阮阴陆陈陎陰陳陶陸隆隋随",
    "隗隨隰隽雋雍雙離雪雲雷霅霍露靖靳鞏鞠鞮韋韓韦韩韶項頊頗頡題顏顓顧项顼顾颇颉颍题颛颜餘饒饶馀馬馮駕駢駱騅騶马驺驾",
    "骆骈骓高鬱鬲魏魚魯鮑鯫鱄鱼鲁鲍鲰鳳麋麥麦麴麹麻黃黄黎黥黨鼂齊齐齧龍龐龔龙龚𬩽𬮱"
);

fn parts(name: &str) -> Option<(&str, &str)> {
    let name = name.trim();
    let (family, given) =
        if let Some((family, given)) = name.split_once([',', '，', ' ', '\t', '\n', '\r']) {
            (family.trim(), given.trim())
        } else {
            let first = name.chars().next()?;
            let len = COMPOUND
                .iter()
                .find(|s| name.len() > s.len() && name.starts_with(**s))
                .map_or_else(
                    || SINGLE.contains(first).then_some(first.len_utf8()),
                    |s| Some(s.len()),
                )?;
            name.split_at(len)
        };
    if !(1..=4).contains(&family.chars().count())
        || !(1..=2).contains(&given.chars().count())
        || !family
            .chars()
            .chain(given.chars())
            .all(|c| c.to_pinyin().is_some())
    {
        return None;
    }
    Some((family, given))
}

fn formatted_names(item: &str) -> Option<String> {
    item.split(['、', '；', ';'])
        .map(|name| {
            let (family, given) = parts(name)?;
            Some(format!("{family}, {given}"))
        })
        .collect::<Option<Vec<_>>>()
        .map(|names| names.join(" and "))
}

pub(super) fn normalize(value: &str) -> Option<String> {
    let (text, open, close) = cleanup::literal(value)?;
    let mut result = open.to_string();
    let mut start = 0;
    let mut changed = false;
    for end in cleanup::name_separators(text)
        .into_iter()
        .chain(std::iter::once(text.len()))
    {
        let item = &text[start..end];
        if let Some(formatted) = formatted_names(item) {
            let name = item.trim();
            let lead = item.len() - item.trim_start().len();
            changed |= formatted != name;
            result.push_str(&item[..lead]);
            result.push_str(&formatted);
            result.push_str(&item[lead + name.len()..]);
        } else {
            result.push_str(item);
        }
        if end < text.len() {
            result.push_str(&text[end..end + 3]);
            start = end + 3;
        }
    }
    result.push(close);
    changed.then_some(result)
}

pub(super) fn sort_key(name: &str) -> Option<String> {
    let Some((family, given)) = parts(name) else {
        return name
            .chars()
            .map(|ch| ch.to_pinyin().map(pinyin::Pinyin::plain))
            .collect();
    };
    let mut key = String::new();
    match family {
        "单" | "單" => key.push_str("shan"),
        "解" => key.push_str("xie"),
        "仇" => key.push_str("qiu"),
        "区" | "區" => key.push_str("ou"),
        "曾" => key.push_str("zeng"),
        "查" => key.push_str("zha"),
        "尉迟" | "尉遲" => key.push_str("yuchi"),
        "长孙" | "長孫" => key.push_str("zhangsun"),
        "澹台" | "澹臺" => key.push_str("tantai"),
        "万俟" | "萬俟" => key.push_str("moqi"),
        _ => {
            for ch in family.chars() {
                key.push_str(ch.to_pinyin()?.plain());
            }
        }
    }
    key.push('\0');
    for ch in given.chars() {
        key.push_str(ch.to_pinyin()?.plain());
    }
    Some(key)
}
