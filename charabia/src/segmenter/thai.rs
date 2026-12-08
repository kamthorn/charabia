use std::env;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use thaibreak::{BigramModel, MatchOptions, ThaiTrie, Tokenizer};

// Import `Segmenter` trait.
use crate::segmenter::Segmenter;

/// Thai specialized [`Segmenter`].
///
/// This Segmenter uses [thai-break](https://github.com/kamthorn/thai-break): the text is cut
/// on Thai Character Cluster boundaries, the words are chosen by a weighted Viterbi search on
/// its base dictionary, and the words outside of the dictionary are kept together.
///
/// The base dictionary of thai-break has few long compounds, so the parts of a compound word
/// are segments of their own and can be searched.
///
/// The match options of thai-break let a dictionary word match through the typing variants that
/// the `ThaiNormalizer` removes (an invisible char, a
/// mark typed twice, a tone mark typed before the vowel), so that they do not cut a word; the
/// segments are still slices of the original text.
///
/// Runtime dictionary overrides (all optional; unset = embedded base dictionary):
/// - `THAIBREAK_DICT_PATH`: path to a custom base/merged dictionary (`.fst`, `.tsv`, or `.txt`).
/// - `THAIBREAK_WEIGHTS_PATH`: path to a `word-weights.tsv` file applied to the dictionary.
/// - `THAIBREAK_EXTRA_DICT`: one or more extra `.txt`/`.tsv` wordlists (separated by `,` or `:`)
///   overlaid onto the dictionary via `ThaiTrie::add`.
/// - `THAIBREAK_BIGRAMS_PATH`: path to a `bigrams.tsv` file (`THAIBREAK_BIGRAMS_ALPHA`, default `0.15`).
pub struct ThaiSegmenter;

const DEFAULT_EXTRA_WORD_WEIGHT: f64 = 2.0;
const DEFAULT_BIGRAM_ALPHA: f64 = 0.15;

#[derive(Debug, Default)]
struct ThaiDictConfig {
    dict_path: Option<PathBuf>,
    weights_path: Option<PathBuf>,
    extra_dicts: Vec<PathBuf>,
    bigrams_path: Option<PathBuf>,
    bigrams_alpha: f64,
}

impl ThaiDictConfig {
    fn from_env() -> Self {
        let non_empty = |key: &str| {
            env::var(key).ok().and_then(|v| {
                let t = v.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(PathBuf::from(t))
                }
            })
        };

        let extra_dicts = env::var("THAIBREAK_EXTRA_DICT")
            .ok()
            .map(|v| {
                v.split([',', ':'])
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default();

        let bigrams_alpha = env::var("THAIBREAK_BIGRAMS_ALPHA")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .unwrap_or(DEFAULT_BIGRAM_ALPHA);

        Self {
            dict_path: non_empty("THAIBREAK_DICT_PATH"),
            weights_path: non_empty("THAIBREAK_WEIGHTS_PATH"),
            extra_dicts,
            bigrams_path: non_empty("THAIBREAK_BIGRAMS_PATH"),
            bigrams_alpha,
        }
    }
}

fn load_extra_dict_file(trie: &mut ThaiTrie, path: &Path) -> io::Result<usize> {
    let file = File::open(path)?;
    let mut added = 0usize;
    for line in BufReader::new(file).lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split('\t');
        if let Some(word) = parts.next().map(str::trim).filter(|w| !w.is_empty()) {
            let weight = parts
                .next()
                .and_then(|s| s.trim().parse::<f64>().ok())
                .filter(|w| w.is_finite() && *w > 0.0)
                .unwrap_or(DEFAULT_EXTRA_WORD_WEIGHT);
            trie.add(word, weight);
            added += 1;
        }
    }
    Ok(added)
}

fn build_tokenizer(cfg: &ThaiDictConfig) -> Tokenizer {
    let mut trie = match &cfg.dict_path {
        Some(path) => {
            let t = ThaiTrie::load_file(path).unwrap_or_else(|e| {
                panic!("THAIBREAK_DICT_PATH '{}': failed to load dictionary: {e}", path.display())
            });
            eprintln!("[charabia:thai] loaded base dictionary '{}' ({} words)", path.display(), t.len());
            t
        }
        None => ThaiTrie::embedded().expect("the dictionary embedded in thai-break is valid"),
    };

    if let Some(path) = &cfg.weights_path {
        let applied = trie.apply_weights_file(path).unwrap_or_else(|e| {
            panic!("THAIBREAK_WEIGHTS_PATH '{}': failed to load weights: {e}", path.display())
        });
        eprintln!("[charabia:thai] applied word weights '{}' ({applied} words)", path.display());
    }

    for path in &cfg.extra_dicts {
        let added = load_extra_dict_file(&mut trie, path).unwrap_or_else(|e| {
            panic!("THAIBREAK_EXTRA_DICT '{}': failed to load extra dictionary: {e}", path.display())
        });
        eprintln!("[charabia:thai] overlaid extra dictionary '{}' (+{added} entries)", path.display());
    }

    trie.set_compact_lookup(true);

    let bigrams = cfg.bigrams_path.as_ref().map(|path| {
        let model = BigramModel::load_tsv_file(path, cfg.bigrams_alpha).unwrap_or_else(|e| {
            panic!("THAIBREAK_BIGRAMS_PATH '{}': failed to load bigrams: {e}", path.display())
        });
        eprintln!(
            "[charabia:thai] loaded bigrams '{}' ({} pairs, alpha={})",
            path.display(),
            model.len(),
            cfg.bigrams_alpha
        );
        model
    });

    let mut tokenizer = Tokenizer::new(trie, bigrams);
    tokenizer.set_match_options(MatchOptions {
        ignore_invisible: true,
        collapse_repeated_marks: true,
        reorder_tone_marks: true,
    });
    tokenizer
}

static TOKENIZER: LazyLock<Tokenizer> =
    LazyLock::new(|| build_tokenizer(&ThaiDictConfig::from_env()));

impl Segmenter for ThaiSegmenter {
    fn segment_str<'o>(&self, to_segment: &'o str) -> Box<dyn Iterator<Item = &'o str> + 'o> {
        let mut boundaries = TOKENIZER.boundaries(to_segment);
        // the abbreviation mark ฯ ends the word before it, which the
        // ThaiAbbreviationNormalizer then removes from the lemma (เกล้าฯ, not เกล้า and ฯ).
        let mut i = 1;
        while i + 1 < boundaries.len() {
            let (before, mark) = (
                &to_segment[boundaries[i - 1]..boundaries[i]],
                &to_segment[boundaries[i]..boundaries[i + 1]],
            );
            if mark == "ฯ" && !before.trim().is_empty() {
                boundaries.remove(i);
            } else {
                i += 1;
            }
        }
        Box::new((1..boundaries.len()).map(move |i| &to_segment[boundaries[i - 1]..boundaries[i]]))
    }
}

/// [`Segmenter`] for the Thai names of people, used for the Thai text with the Khmer locale:
/// the text is only cut by the separators, so that a name is a single word, and the prefix
/// search and the typo tolerance apply to the whole name.
pub struct ThaiNameSegmenter;

impl Segmenter for ThaiNameSegmenter {
    fn segment_str<'o>(&self, to_segment: &'o str) -> Box<dyn Iterator<Item = &'o str> + 'o> {
        Box::new(std::iter::once(to_segment))
    }
}

// Test the segmenter:
#[cfg(test)]
mod test {
    use crate::segmenter::test::test_segmenter;

    const TEXT: &str = "ภาษาไทยง่ายนิดเดียว ไก่ขันตอนเช้าบนขันน้ำ ฉันสระผมที่สระน้ำด้วยน้ำยาสระผม 123 456";

    // the compounds are split into words, so that their parts can be searched.
    const SEGMENTED: &[&str] = &[
        "ภาษา",
        "ไทย",
        "ง่าย",
        "นิดเดียว",
        " ",
        "ไก่",
        "ขัน",
        "ตอน",
        "เช้า",
        "บน",
        "ขัน",
        "น้ำ",
        " ",
        "ฉัน",
        "สระ",
        "ผม",
        "ที่",
        "สระ",
        "น้ำ",
        "ด้วย",
        "น้ำยา",
        "สระ",
        "ผม",
        " ",
        "123",
        " ",
        "456",
    ];

    // the normalization keeps the Thai vowels and tone marks.
    const TOKENIZED: &[&str] = SEGMENTED;

    // Macro that run several tests on the Segmenter.
    test_segmenter!(ThaiSegmenter, TEXT, SEGMENTED, TOKENIZED, Script::Thai, Language::Tha);

    fn segment_thai(text: &str) -> Vec<&str> {
        ThaiSegmenter.segment_str(text).collect()
    }

    #[test]
    fn parts_of_compounds_are_segments() {
        assert_eq!(segment_thai("ข้าวมันไก่"), ["ข้าว", "มัน", "ไก่"]);
        assert_eq!(segment_thai("ปัญญาประดิษฐ์"), ["ปัญญา", "ประดิษฐ์"]);
        assert_eq!(segment_thai("คุณภาพชีวิตผู้สูงอายุ"), ["คุณภาพ", "ชีวิต", "ผู้", "สูง", "อายุ"]);
    }

    #[test]
    fn words_of_the_dictionary_are_not_split() {
        for word in ["กรมธรรม์", "มหาวิทยาลัย", "กระทรวง", "นายก"]
        {
            assert_eq!(segment_thai(word), [word]);
        }
    }

    #[test]
    fn vowels_and_tone_marks_are_not_split_from_their_consonant() {
        assert_eq!(segment_thai("ดีดู"), ["ดี", "ดู"]);
        assert_eq!(segment_thai("ไม่มีใครรู้"), ["ไม่", "มี", "ใคร", "รู้"]);
    }

    #[test]
    fn numbers_are_not_split() {
        assert_eq!(segment_thai("ปี2024ราคา๑๒๓บาท"), ["ปี", "2024", "ราคา", "๑๒๓", "บาท"]);
    }

    #[test]
    fn typing_variants_are_segmented_like_the_normalized_text() {
        for (variant, expected) in [
            ("ภูมิ\u{200d}ปัญญา", &["ภูมิ\u{200d}ปัญญา"][..]),
            ("และ\u{200b}แนวทาง", &["และ\u{200b}", "แนวทาง"][..]),
            ("\u{feff}การตีตรา", &["\u{feff}การ", "ตี", "ตรา"][..]),
            ("เพื่\u{ad}อศึกษา", &["เพื่\u{ad}อ", "ศึกษา"][..]),
            ("เพื่่อการเกษตร", &["เพื่่อ", "การ", "เกษตร"][..]),
            ("เเรงจูงใจ", &["เเรง", "จูง", "ใจ"][..]),
            ("ท\u{e48}\u{e35}ดิน", &["ท\u{e48}\u{e35}ดิน"][..]),
        ] {
            assert_eq!(segment_thai(variant), expected, "{variant:?}");
        }

        let tokens: Vec<_> =
            crate::Tokenize::tokenize(&"ภูมิ\u{200d}ปัญญาและ\u{200b}ท\u{e48}\u{e35}ดิน")
                .map(|t| t.lemma().to_string())
                .collect();
        assert_eq!(tokens, ["ภูมิปัญญา", "และ", "ที่ดิน"]);
    }

    fn words(text: &str) -> Vec<String> {
        crate::Tokenize::tokenize(&text)
            .filter(|t| t.is_word())
            .map(|t| t.lemma().to_string())
            .collect()
    }

    #[test]
    fn the_repetition_mark_is_a_separator() {
        assert_eq!(words("สิ่งต่างๆ"), ["สิ่ง", "ต่าง"]);
        assert_eq!(words("เด็ก ๆ ชอบ"), ["เด็ก", "ชอบ"]);
    }

    #[test]
    fn the_abbreviation_mark_is_removed_from_the_word() {
        assert_eq!(words("กรุงเทพฯ"), ["กรุงเทพ"]);
        assert_eq!(words("ทูลเกล้าฯ ถวาย"), ["ทูล", "เกล้า", "ถวาย"]);
        assert_eq!(words("ผลไม้ ฯลฯ"), ["ผลไม้", "ฯลฯ"]);
    }

    #[test]
    fn the_full_stop_of_a_thai_abbreviation_is_a_soft_separator() {
        use crate::{SeparatorKind, TokenKind};
        let hard = |text: &str| {
            crate::Tokenize::tokenize(&text)
                .filter(|t| t.kind == TokenKind::Separator(SeparatorKind::Hard))
                .count()
        };
        assert_eq!(hard("พ.ศ. ๒๕๖๗"), 0);
        assert_eq!(hard("ผศ.ดร. สมชาย"), 0);
        assert_eq!(hard("กทม. และ"), 0);
        // the end of a sentence stays a hard separator.
        assert_eq!(hard("คนไทย. ต่อไป"), 1);
        assert_eq!(hard("ข้อ 1. การวิจัย"), 1);
        assert_eq!(hard("end. Next"), 1);
    }

    #[test]
    fn segments_cover_the_whole_text() {
        for text in [
            "",
            "a",
            "ๆๆ",
            "เ",
            "ั",
            "\u{e4d}",
            "\u{e4d}\u{e49}",
            "ก\u{e4d}\u{e49}",
            "กกกกกกกกกกกกกกกก",
            "ภาษาไทย123abc",
            "\u{200b}",
            "\u{200b}\u{200b}ก",
            "ก\u{200b}",
            "เเ",
            "่ี",
        ] {
            assert_eq!(segment_thai(text).concat(), text);
        }
    }

    #[test]
    fn thai_names_are_not_segmented_with_the_khmer_locale() {
        use crate::{Language, TokenizerBuilder};

        let mut builder = TokenizerBuilder::default();
        let allow_list = [Language::Khm];
        builder.allow_list(&allow_list);
        let tokenizer = builder.build();
        let words: Vec<_> = tokenizer
            .tokenize("วัลลภา มูลเมือง")
            .filter(|t| t.is_word())
            .map(|t| t.lemma().to_string())
            .collect();
        assert_eq!(words, ["วัลลภา", "มูลเมือง"]);

        // the other locales and the detected language still segment the text.
        for allow_list in [&[Language::Eng][..], &[Language::Tha][..], &[][..]] {
            let mut builder = TokenizerBuilder::default();
            if !allow_list.is_empty() {
                builder.allow_list(allow_list);
            }
            let tokenizer = builder.build();
            let words: Vec<_> = tokenizer
                .tokenize("ข้าวมันไก่")
                .filter(|t| t.is_word())
                .map(|t| t.lemma().to_string())
                .collect();
            assert_eq!(words, ["ข้าว", "มัน", "ไก่"], "{allow_list:?}");
        }
    }

    #[test]
    fn runtime_extra_dict_overlay_segments_academic_oov_words() {
        use std::io::Write;
        use super::{build_tokenizer, ThaiDictConfig, DEFAULT_BIGRAM_ALPHA};

        let dir = std::env::temp_dir().join(format!("charabia_thai_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let extra_tsv = dir.join("extra.tsv");
        let extra_txt = dir.join("extra.txt");
        {
            let mut f = std::fs::File::create(&extra_tsv).unwrap();
            writeln!(f, "# Academic terms").unwrap();
            writeln!(f, "สหสัมพันธ์\t3.5").unwrap();
            writeln!(f, "ยามาเน่\t3.5").unwrap();
            writeln!(f, "เครจซี่\t3.5").unwrap();
            writeln!(f, "มอร์แกน\t3.5").unwrap();
        }
        {
            let mut f = std::fs::File::create(&extra_txt).unwrap();
            writeln!(f, "เกมมิฟิเคชัน").unwrap();
            writeln!(f, "อาชีวอนามัย").unwrap();
        }

        let cfg = ThaiDictConfig {
            extra_dicts: vec![extra_tsv.clone(), extra_txt.clone()],
            bigrams_alpha: DEFAULT_BIGRAM_ALPHA,
            ..Default::default()
        };
        let tokenizer = build_tokenizer(&cfg);
        let seg = |s: &str| tokenizer.tokenize(s, false);

        assert_eq!(
            seg("การวิเคราะห์สหสัมพันธ์ด้วยสูตรยามาเน่และเครจซี่มอร์แกน"),
            ["การ", "วิเคราะห์", "สหสัมพันธ์", "ด้วย", "สูตร", "ยามาเน่", "และ", "เครจซี่", "มอร์แกน"]
        );
        assert_eq!(
            seg("การเรียนรู้แบบเกมมิฟิเคชันและอาชีวอนามัย"),
            ["การ", "เรียนรู้", "แบบ", "เกมมิฟิเคชัน", "และ", "อาชีวอนามัย"]
        );
        // Embedded base dictionary compounds remain segmented into searchable parts.
        assert_eq!(seg("ข้าวมันไก่"), ["ข้าว", "มัน", "ไก่"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runtime_custom_dict_weights_and_bigrams_load() {
        use std::io::Write;
        use super::{build_tokenizer, ThaiDictConfig, DEFAULT_BIGRAM_ALPHA};

        let dir = std::env::temp_dir().join(format!("charabia_thai_custom_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dict_tsv = dir.join("dict.tsv");
        let weights_tsv = dir.join("weights.tsv");
        let bigrams_tsv = dir.join("bigrams.tsv");
        {
            let mut f = std::fs::File::create(&dict_tsv).unwrap();
            for w in ["ตา", "กลม", "ตาก", "ลม", "เขา", "ไป", "ริม", "ทะเล"] {
                writeln!(f, "{w}\t1.0").unwrap();
            }
        }
        {
            let mut f = std::fs::File::create(&weights_tsv).unwrap();
            writeln!(f, "ตาก\t2.0").unwrap();
            writeln!(f, "ลม\t2.0").unwrap();
        }
        {
            let mut f = std::fs::File::create(&bigrams_tsv).unwrap();
            writeln!(f, "ตาก\tลม\t500").unwrap();
        }

        let cfg = ThaiDictConfig {
            dict_path: Some(dict_tsv),
            weights_path: Some(weights_tsv),
            bigrams_path: Some(bigrams_tsv),
            bigrams_alpha: DEFAULT_BIGRAM_ALPHA,
            ..Default::default()
        };
        let tokenizer = build_tokenizer(&cfg);
        assert_eq!(
            tokenizer.tokenize("เขาไปตากลมริมทะเล", false),
            ["เขา", "ไป", "ตาก", "ลม", "ริม", "ทะเล"]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
