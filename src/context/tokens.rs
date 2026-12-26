//! Поділ тексту на частини слів так, як цього очікує модель (Unigram зі словника XLM-RoBERTa).

use serde::Deserialize;
use std::{collections::HashMap, path::Path};

const START: i64 = 0;
const END: i64 = 2;
const UNKNOWN: i64 = 3;
/// Наскільки невідома літера гірша за найрідкіснішу частину словника.
const UNKNOWN_PENALTY: f32 = 10.0;
/// Позначка початку слова.
const SPACE: char = '\u{2581}';

pub struct Tokenizer {
    parts: HashMap<Box<str>, (i64, f32)>,
    longest: usize,
    unknown: f32,
}

#[derive(Deserialize)]
struct File {
    model: Model,
}

#[derive(Deserialize)]
struct Model {
    vocab: Vec<(Box<str>, f32)>,
}

impl Tokenizer {
    pub fn load(path: &Path) -> Result<Self, String> {
        let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
        let file: File = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        Ok(Self::new(file.model.vocab))
    }

    fn new(vocab: Vec<(Box<str>, f32)>) -> Self {
        let unknown = vocab.iter().fold(0.0f32, |low, (_, score)| low.min(*score)) - UNKNOWN_PENALTY;
        let longest = vocab.iter().map(|(part, _)| part.chars().count()).max().unwrap_or(1);
        // Перші чотири записи службові й у тексті не трапляються.
        let parts = vocab.into_iter().enumerate().skip(4).map(|(i, (part, score))| (part, (i as i64, score))).collect();
        Self { parts, longest, unknown }
    }

    /// Номери частин разом із позначками початку й кінця, не більше ніж `limit`.
    pub fn encode(&self, text: &str, limit: usize) -> Vec<i64> {
        let mut ids = vec![START];
        for word in plain(text).split_whitespace() {
            self.word(word, &mut ids);
        }
        ids.truncate(limit.saturating_sub(1));
        ids.push(END);
        ids
    }

    /// Найімовірніший поділ слова на частини.
    fn word(&self, word: &str, ids: &mut Vec<i64>) {
        let text: String = std::iter::once(SPACE).chain(word.chars()).collect();
        let ends: Vec<usize> = text.char_indices().map(|(i, _)| i).chain([text.len()]).collect();
        let count = ends.len() - 1;
        // Для кожної межі: найкраща оцінка, звідки прийшли, номер частини.
        let mut best = vec![(f32::NEG_INFINITY, 0, UNKNOWN); count + 1];
        best[0].0 = 0.0;
        for from in 0..count {
            let score = best[from].0;
            let mut single = false;
            for to in from + 1..=count.min(from + self.longest) {
                if let Some((id, part)) = self.parts.get(&text[ends[from]..ends[to]]) {
                    single |= to == from + 1;
                    if score + part > best[to].0 {
                        best[to] = (score + part, from, *id);
                    }
                }
            }
            if !single && score + self.unknown > best[from + 1].0 {
                best[from + 1] = (score + self.unknown, from, UNKNOWN);
            }
        }
        let (mut at, start) = (count, ids.len());
        while at > 0 {
            // Кілька невідомих літер поспіль - одна невідома частина.
            if best[at].2 != UNKNOWN || ids.len() == start || ids.last() != Some(&UNKNOWN) {
                ids.push(best[at].2);
            }
            at = best[at].1;
        }
        ids[start..].reverse();
    }
}

/// Символи, які модель бачила лише в простішому вигляді.
fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '№' => out.push_str("No"),
            '…' => out.push_str("..."),
            'ﬁ' => out.push_str("fi"),
            'ﬂ' => out.push_str("fl"),
            '½' => out.push_str("1\u{2044}2"),
            '²' => out.push('2'),
            '³' => out.push('3'),
            c if c.is_control() && !c.is_whitespace() => {}
            '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{feff}' => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_are_split_the_likeliest_way() {
        let vocab = [("<s>", 0.0), ("<pad>", 0.0), ("</s>", 0.0), ("<unk>", 0.0), ("▁", -4.0), ("▁під", -5.0), ("пис", -5.0), ("▁підпис", -8.0), ("у", -3.0), ("п", -6.0)];
        let t = Tokenizer::new(vocab.map(|(p, s)| (p.into(), s)).into());
        assert_eq!(t.encode("підпису", 9), [START, 7, 8, END]);
        assert_eq!(t.encode(" під\nпису ", 9), [START, 5, 4, 6, 8, END]);
        assert_eq!(t.encode("п??у", 9), [START, 4, 9, UNKNOWN, 8, END]);
        assert_eq!(t.encode("", 9), [START, END]);
        assert_eq!(t.encode("у у у у", 4), [START, 4, 8, END]);
    }
}
