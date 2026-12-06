//! A run the model cut off (it hit its generation budget or began repeating
//! itself) is run again as two halves, cut at the quietest point near the
//! middle. This module picks that point and joins the parts' transcripts back
//! into one, timed from the start of the whole audio.

use transcribe_cpp::{Segment, TimestampKind, Transcript};

use crate::audio_toolkit::chunking::join_transcripts;

const RATE: usize = 16_000;
const SAMPLES_PER_MS: usize = RATE / 1_000;
/// Audio shorter than this is not cut again: a part is never under a third
/// of it.
const MIN_SPLIT_SAMPLES: usize = 8 * RATE;
/// The cut goes to the middle of the quietest stretch this long.
const QUIET_SAMPLES: usize = RATE / 10;

/// A part of the audio and its transcript, timed from the part's start.
pub(super) struct Piece {
    /// Where the part starts in the whole audio, in samples.
    pub offset: usize,
    pub len: usize,
    pub transcript: Transcript,
}

/// Where to cut `pcm` in two: the quietest point of its middle third. `None`
/// when it is too short to cut.
pub(super) fn split_point(pcm: &[f32]) -> Option<usize> {
    if pcm.len() < MIN_SPLIT_SAMPLES {
        return None;
    }
    let third = pcm.len() / 3;
    let (quietest, _) = pcm[third..2 * third]
        .chunks_exact(QUIET_SAMPLES)
        .map(|stretch| stretch.iter().map(|s| s * s).sum::<f32>())
        .enumerate()
        .min_by(|a, b| a.1.total_cmp(&b.1))?;
    Some(third + quietest * QUIET_SAMPLES + QUIET_SAMPLES / 2)
}

/// One transcript from the parts', in order. Times and row indices are moved
/// to the whole audio; a part the model gave no times for becomes one segment
/// over its audio, so its text is still placed to within the part.
pub(super) fn merge(pieces: Vec<Piece>) -> Transcript {
    let texts: Vec<&str> = pieces.iter().map(|p| p.transcript.text.as_str()).collect();
    let raw_texts: Vec<&str> = pieces
        .iter()
        .map(|p| p.transcript.raw_text.as_str())
        .collect();
    let mut languages = pieces.iter().map(|p| p.transcript.language.as_deref());
    let language = languages
        .next()
        .flatten()
        .filter(|first| languages.all(|language| language == Some(*first)))
        .map(str::to_string);

    let mut merged = Transcript {
        text: join_transcripts(&texts),
        raw_text: join_transcripts(&raw_texts),
        language,
        timestamp_kind: TimestampKind::Token,
        ..Default::default()
    };
    for Piece {
        offset,
        len,
        transcript,
    } in pieces
    {
        let shift = (offset / SAMPLES_PER_MS) as i64;
        let segments_before = merged.segments.len() as i32;
        let words_before = merged.words.len() as i32;
        let tokens_before = merged.tokens.len() as i32;
        merged.timings.mel_ms += transcript.timings.mel_ms;
        merged.timings.encode_ms += transcript.timings.encode_ms;
        merged.timings.decode_ms += transcript.timings.decode_ms;

        let timed = !transcript.words.is_empty() || transcript.segments.iter().any(|s| s.t1_ms > 0);
        if !timed {
            merged.timestamp_kind = coarser(merged.timestamp_kind, TimestampKind::Segment);
            if !transcript.text.trim().is_empty() {
                merged.segments.push(Segment {
                    t0_ms: shift,
                    t1_ms: shift + (len / SAMPLES_PER_MS) as i64,
                    first_word: words_before,
                    first_token: tokens_before,
                    text: transcript.text,
                    ..Default::default()
                });
            }
            continue;
        }

        merged.timestamp_kind = coarser(merged.timestamp_kind, transcript.timestamp_kind);
        merged
            .segments
            .extend(transcript.segments.into_iter().map(|mut segment| {
                segment.t0_ms += shift;
                segment.t1_ms += shift;
                segment.first_word += words_before;
                segment.first_token += tokens_before;
                segment
            }));
        merged
            .speaker_segments
            .extend(transcript.speaker_segments.into_iter().map(|mut turn| {
                turn.t0_ms += shift;
                turn.t1_ms += shift;
                turn
            }));
        merged
            .words
            .extend(transcript.words.into_iter().map(|mut word| {
                word.t0_ms += shift;
                word.t1_ms += shift;
                word.seg_index += segments_before;
                word.first_token += tokens_before;
                word
            }));
        merged
            .tokens
            .extend(transcript.tokens.into_iter().map(|mut token| {
                token.t0_ms += shift;
                token.t1_ms += shift;
                token.seg_index += segments_before;
                token.word_index += words_before;
                token
            }));
    }
    merged
}

/// The coarser of two timestamp granularities.
fn coarser(a: TimestampKind, b: TimestampKind) -> TimestampKind {
    let detail = |kind| match kind {
        TimestampKind::Token => 3,
        TimestampKind::Word => 2,
        TimestampKind::Segment => 1,
        _ => 0,
    };
    if detail(a) <= detail(b) {
        a
    } else {
        b
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use transcribe_cpp::Word;

    #[test]
    fn cuts_at_the_quietest_point_near_the_middle() {
        assert_eq!(split_point(&vec![0.5; MIN_SPLIT_SAMPLES - 1]), None);

        // Loud throughout, with pauses at 2 s (outside the middle third) and 16 s.
        let mut pcm = vec![0.5; 30 * RATE];
        pcm[2 * RATE..2 * RATE + RATE / 2].fill(0.0);
        pcm[16 * RATE..16 * RATE + RATE / 2].fill(0.0);
        let cut = split_point(&pcm).unwrap();
        assert!((16 * RATE..16 * RATE + RATE / 2).contains(&cut), "{cut}");
    }

    #[test]
    fn parts_are_timed_from_the_start_of_the_whole() {
        let timed = Transcript {
            text: "hello there".into(),
            timestamp_kind: TimestampKind::Word,
            segments: vec![Segment {
                t0_ms: 100,
                t1_ms: 900,
                n_words: 2,
                text: "hello there".into(),
                ..Default::default()
            }],
            words: vec![
                Word {
                    t0_ms: 100,
                    t1_ms: 400,
                    text: "hello".into(),
                    ..Default::default()
                },
                Word {
                    t0_ms: 500,
                    t1_ms: 900,
                    text: "there".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let merged = merge(vec![
            Piece {
                offset: 0,
                len: 10 * RATE,
                transcript: timed.clone(),
            },
            Piece {
                offset: 10 * RATE,
                len: 5 * RATE,
                transcript: timed,
            },
        ]);
        assert_eq!(merged.text, "hello there hello there");
        assert_eq!(merged.timestamp_kind, TimestampKind::Word);
        assert_eq!(
            (merged.segments[1].t0_ms, merged.segments[1].t1_ms),
            (10_100, 10_900)
        );
        assert_eq!(merged.segments[1].first_word, 2);
        assert_eq!(
            (merged.words[3].t0_ms, merged.words[3].seg_index),
            (10_500, 1)
        );
    }

    #[test]
    fn an_untimed_part_becomes_a_segment_over_its_audio() {
        let untimed = |text: &str, language: &str| Transcript {
            text: text.into(),
            language: Some(language.into()),
            timestamp_kind: TimestampKind::None,
            ..Default::default()
        };
        let piece = |offset: usize, transcript| Piece {
            offset,
            len: 4 * RATE,
            transcript,
        };
        let merged = merge(vec![
            piece(0, untimed("one", "en")),
            piece(4 * RATE, untimed(" ", "en")),
            piece(8 * RATE, untimed("three", "en")),
        ]);
        assert_eq!(merged.text, "one three");
        assert_eq!(merged.language.as_deref(), Some("en"));
        assert_eq!(merged.timestamp_kind, TimestampKind::Segment);
        let spans: Vec<_> = merged
            .segments
            .iter()
            .map(|s| (s.t0_ms, s.t1_ms, s.text.as_str()))
            .collect();
        assert_eq!(spans, [(0, 4_000, "one"), (8_000, 12_000, "three")]);

        let mixed = merge(vec![
            piece(0, untimed("uno", "es")),
            piece(4 * RATE, untimed("two", "en")),
        ]);
        assert_eq!(mixed.language, None);
    }
}
