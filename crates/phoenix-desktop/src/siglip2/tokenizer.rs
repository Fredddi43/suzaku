//! Pure-Rust SentencePiece `tokenizer.model` protobuf parser and encoder for SigLIP2.
//!
//! Supports both Unigram (Viterbi dynamic programming) and BPE (priority-queue greedy merges),
//! plus UTF-8 byte-fallback tokens (`<0x00>`..`<0xFF>`), lowercase normalization, `▁` (`\u{2581}`)
//! word-boundary replacement, truncation to `<= 63` tokens + `<eos>`, and padding to 64 tokens.
//! Zero external protobuf or tokenizer crates are required (`#![forbid(unsafe_code)]`).

use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap};
use std::fs;
use std::path::Path;

use phoenix_core::{PhoenixError, Result};

/// Fixed SigLIP2 text sequence length.
pub const MAX_SEQ_LEN: usize = 64;
/// SentencePiece word-boundary marker (`U+2581` LOWER ONE EIGHTH BLOCK).
const SPIECE_UNDERLINE: char = '\u{2581}';

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelType {
    Unigram,
    Bpe,
    Word,
    Char,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PieceType {
    Normal,
    Unknown,
    Control,
    UserDefined,
    Unused,
    Byte,
}

#[derive(Debug, Clone)]
struct PieceEntry {
    piece: String,
    score: f32,
    ty: PieceType,
}

/// Decoded SentencePiece tokenizer ready for SigLIP2 text encoding.
#[derive(Debug, Clone)]
pub struct SentencePieceTokenizer {
    model_type: ModelType,
    piece_to_id: HashMap<String, (u32, f32)>,
    byte_tokens: [Option<u32>; 256],
    max_piece_bytes: usize,
    min_score: f32,
    unk_id: u32,
    eos_id: u32,
    pad_id: u32,
    add_dummy_prefix: bool,
    remove_extra_whitespaces: bool,
    #[cfg(test)]
    vocab_size: usize,
}

/// Encoded fixed-length SigLIP2 text inputs (`[1, 64]` `i64` tensors).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedText {
    pub input_ids: [i64; MAX_SEQ_LEN],
    pub attention_mask: [i64; MAX_SEQ_LEN],
    pub token_count: usize,
}

impl SentencePieceTokenizer {
    pub fn from_file(path: &Path) -> Result<Self> {
        let bytes = fs::read(path).map_err(|e| {
            PhoenixError::InvalidInput(format!("Could not read {}: {e}", path.display()))
        })?;
        Self::from_protobuf_bytes(&bytes)
    }

    pub fn from_protobuf_bytes(data: &[u8]) -> Result<Self> {
        if data.is_empty() {
            return Err(proto_err("empty tokenizer protobuf"));
        }
        let mut pieces: Vec<PieceEntry> = Vec::new();
        let mut model_type = ModelType::Unigram;
        let mut spec_unk_id: Option<i32> = None;
        let mut spec_eos_id: Option<i32> = None;
        let mut spec_pad_id: Option<i32> = None;
        let mut add_dummy_prefix = true;
        let mut remove_extra_whitespaces = true;

        let mut cur = ProtoCursor::new(data);
        while !cur.is_eof() {
            let (field, wire) = cur.read_tag()?;
            match (field, wire) {
                (1, 2) => {
                    let sub = cur.read_bytes()?;
                    pieces.push(parse_sentence_piece(sub)?);
                }
                (2, 2) => {
                    let sub = cur.read_bytes()?;
                    parse_trainer_spec(
                        sub,
                        &mut model_type,
                        &mut spec_unk_id,
                        &mut spec_eos_id,
                        &mut spec_pad_id,
                    )?;
                }
                (3, 2) => {
                    let sub = cur.read_bytes()?;
                    parse_normalizer_spec(
                        sub,
                        &mut add_dummy_prefix,
                        &mut remove_extra_whitespaces,
                    )?;
                }
                (_, w) => cur.skip(w)?,
            }
        }

        if pieces.is_empty() {
            return Err(proto_err("tokenizer contains no pieces"));
        }

        let mut piece_to_id: HashMap<String, (u32, f32)> = HashMap::with_capacity(pieces.len());
        let mut byte_tokens = [None; 256];
        let mut max_piece_bytes = 0usize;
        let mut min_score = 0.0f32;
        let mut found_unk: Option<u32> = None;
        let mut found_eos: Option<u32> = None;
        let mut found_pad: Option<u32> = None;

        for (idx, entry) in pieces.iter().enumerate() {
            let id =
                u32::try_from(idx).map_err(|_| proto_err("tokenizer vocabulary exceeds u32"))?;
            let score = if entry.score.is_finite() {
                entry.score
            } else {
                0.0
            };
            if score < min_score {
                min_score = score;
            }
            if let Some(byte) = parse_byte_piece(&entry.piece) {
                byte_tokens[usize::from(byte)] = Some(id);
            }
            match entry.ty {
                PieceType::Unknown => {
                    if found_unk.is_none() {
                        found_unk = Some(id);
                    }
                }
                PieceType::Control => match entry.piece.as_str() {
                    "<eos>" | "</s>" if found_eos.is_none() => {
                        found_eos = Some(id);
                    }
                    "<pad>" if found_pad.is_none() => {
                        found_pad = Some(id);
                    }
                    "<unk>" if found_unk.is_none() => {
                        found_unk = Some(id);
                    }
                    _ => {}
                },
                PieceType::Normal | PieceType::UserDefined => {
                    if !entry.piece.is_empty() {
                        max_piece_bytes = max_piece_bytes.max(entry.piece.len());
                        piece_to_id
                            .entry(entry.piece.clone())
                            .or_insert((id, score));
                    }
                }
                PieceType::Byte | PieceType::Unused => {}
            }
        }

        let valid_id = |raw: Option<i32>| -> Option<u32> {
            let v = raw?;
            if v < 0 {
                return None;
            }
            let u = v as u32;
            ((u as usize) < pieces.len()).then_some(u)
        };

        let unk_id = valid_id(spec_unk_id).or(found_unk).unwrap_or(0);
        let eos_id = valid_id(spec_eos_id)
            .or(found_eos)
            .unwrap_or(if pieces.len() > 1 { 1 } else { 0 });
        let pad_id = valid_id(spec_pad_id).or(found_pad).unwrap_or(0);

        Ok(Self {
            model_type,
            piece_to_id,
            byte_tokens,
            max_piece_bytes,
            min_score,
            unk_id,
            eos_id,
            pad_id,
            add_dummy_prefix,
            remove_extra_whitespaces,
            #[cfg(test)]
            vocab_size: pieces.len(),
        })
    }

    #[cfg(test)]
    pub fn vocab_size(&self) -> usize {
        self.vocab_size
    }

    #[cfg(test)]
    pub fn model_type(&self) -> ModelType {
        self.model_type
    }

    #[cfg(test)]
    pub fn eos_id(&self) -> u32 {
        self.eos_id
    }

    #[cfg(test)]
    pub fn pad_id(&self) -> u32 {
        self.pad_id
    }

    /// Lowercases `text` per SigLIP2, normalizes whitespace to `▁`, encodes using the model's
    /// algorithm (BPE or Unigram) with `<0xXX>` byte fallback, truncates to `<= 63` tokens,
    /// appends `<eos>`, and pads to 64 tokens with `<pad>`.
    pub fn encode_siglip2(&self, text: &str) -> EncodedText {
        let normalized = self.normalize_siglip2(text);
        let mut ids = if normalized.is_empty() {
            Vec::new()
        } else {
            match self.model_type {
                ModelType::Bpe => self.encode_bpe(&normalized),
                ModelType::Unigram | ModelType::Word | ModelType::Char => {
                    self.encode_unigram(&normalized)
                }
            }
        };

        if ids.len() >= MAX_SEQ_LEN {
            ids.truncate(MAX_SEQ_LEN - 1);
        }
        ids.push(self.eos_id);
        let token_count = ids.len();

        let mut input_ids = [i64::from(self.pad_id); MAX_SEQ_LEN];
        let mut attention_mask = [0i64; MAX_SEQ_LEN];
        for (i, id) in ids.into_iter().enumerate() {
            input_ids[i] = i64::from(id);
            attention_mask[i] = 1;
        }
        EncodedText {
            input_ids,
            attention_mask,
            token_count,
        }
    }

    fn normalize_siglip2(&self, text: &str) -> String {
        let lower = text.to_lowercase();
        if self.remove_extra_whitespaces {
            let trimmed = lower.trim();
            if trimmed.is_empty() {
                return String::new();
            }
            let mut out = String::with_capacity(trimmed.len() + 4);
            if self.add_dummy_prefix && !trimmed.starts_with(SPIECE_UNDERLINE) {
                out.push(SPIECE_UNDERLINE);
            }
            // Match SentencePiece / Gemma normalizer: collapse runs of ASCII spaces to `▁` while
            // preserving `\n` and `\t` control whitespace.
            let mut prev_space = false;
            for ch in trimmed.chars() {
                if ch == ' ' {
                    if !prev_space {
                        out.push(SPIECE_UNDERLINE);
                        prev_space = true;
                    }
                } else {
                    prev_space = false;
                    out.push(ch);
                }
            }
            out
        } else {
            if lower.is_empty() {
                return String::new();
            }
            let mut out = String::with_capacity(lower.len() + 4);
            if self.add_dummy_prefix && !lower.starts_with(SPIECE_UNDERLINE) {
                out.push(SPIECE_UNDERLINE);
            }
            for ch in lower.chars() {
                if ch == ' ' {
                    out.push(SPIECE_UNDERLINE);
                } else {
                    out.push(ch);
                }
            }
            out
        }
    }

    fn push_fallback(&self, segment: &str, out: &mut Vec<u32>) {
        let all_bytes_known = segment
            .as_bytes()
            .iter()
            .all(|&b| self.byte_tokens[usize::from(b)].is_some());
        if all_bytes_known && !segment.is_empty() {
            for &b in segment.as_bytes() {
                if let Some(id) = self.byte_tokens[usize::from(b)] {
                    out.push(id);
                }
            }
        } else {
            out.push(self.unk_id);
        }
    }

    /// Unigram Viterbi dynamic programming over UTF-8 char boundaries.
    fn encode_unigram(&self, text: &str) -> Vec<u32> {
        let mut boundaries: Vec<usize> = text.char_indices().map(|(idx, _)| idx).collect();
        boundaries.push(text.len());
        let n = boundaries.len() - 1;
        if n == 0 {
            return Vec::new();
        }

        // Map byte offset -> boundary index for O(1) transitions.
        let mut best_score = vec![f64::NEG_INFINITY; n + 1];
        let mut back_prev = vec![0usize; n + 1];
        let mut back_token: Vec<Option<u32>> = vec![None; n + 1];
        best_score[0] = 0.0;
        let unk_penalty = f64::from(self.min_score) - 10.0;

        for start_idx in 0..n {
            let start_score = best_score[start_idx];
            if !start_score.is_finite() {
                continue;
            }
            let start_byte = boundaries[start_idx];
            let mut matched_any = false;
            for end_idx in (start_idx + 1)..=n {
                let end_byte = boundaries[end_idx];
                if end_byte - start_byte > self.max_piece_bytes {
                    break;
                }
                if let Some(&(id, score)) = self.piece_to_id.get(&text[start_byte..end_byte]) {
                    matched_any = true;
                    let cand = start_score + f64::from(score);
                    if cand > best_score[end_idx] {
                        best_score[end_idx] = cand;
                        back_prev[end_idx] = start_idx;
                        back_token[end_idx] = Some(id);
                    }
                }
            }
            if !matched_any {
                let next_idx = start_idx + 1;
                let cand = start_score + unk_penalty;
                if cand > best_score[next_idx] {
                    best_score[next_idx] = cand;
                    back_prev[next_idx] = start_idx;
                    back_token[next_idx] = None;
                }
            }
        }

        let mut spans: Vec<(usize, usize, Option<u32>)> = Vec::new();
        let mut cur = n;
        while cur > 0 {
            let prev = back_prev[cur];
            spans.push((boundaries[prev], boundaries[cur], back_token[cur]));
            cur = prev;
        }
        spans.reverse();

        let mut out = Vec::with_capacity(spans.len());
        for (start, end, token) in spans {
            match token {
                Some(id) => out.push(id),
                None => self.push_fallback(&text[start..end], &mut out),
            }
        }
        out
    }

    /// Greedy highest-score BPE merge loop over UTF-8 character nodes.
    fn encode_bpe(&self, text: &str) -> Vec<u32> {
        #[derive(Clone, Copy)]
        struct Node {
            start: usize,
            end: usize,
            prev: Option<usize>,
            next: Option<usize>,
            alive: bool,
        }

        #[derive(Clone, Copy)]
        struct MergeCandidate {
            score: f32,
            left: usize,
            right: usize,
            start: usize,
            end: usize,
        }

        impl PartialEq for MergeCandidate {
            fn eq(&self, other: &Self) -> bool {
                self.cmp(other) == Ordering::Equal
            }
        }
        impl Eq for MergeCandidate {}
        impl Ord for MergeCandidate {
            fn cmp(&self, other: &Self) -> Ordering {
                self.score
                    .total_cmp(&other.score)
                    .then_with(|| Reverse(self.start).cmp(&Reverse(other.start)))
                    .then_with(|| self.end.cmp(&other.end))
                    .then_with(|| self.left.cmp(&other.left))
                    .then_with(|| self.right.cmp(&other.right))
            }
        }
        impl PartialOrd for MergeCandidate {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }

        let mut nodes: Vec<Node> = Vec::new();
        for (idx, ch) in text.char_indices() {
            let pos = nodes.len();
            nodes.push(Node {
                start: idx,
                end: idx + ch.len_utf8(),
                prev: pos.checked_sub(1),
                next: None,
                alive: true,
            });
            if pos > 0 {
                nodes[pos - 1].next = Some(pos);
            }
        }
        if nodes.is_empty() {
            return Vec::new();
        }

        let mut heap: BinaryHeap<MergeCandidate> = BinaryHeap::new();
        let try_push =
            |left: usize, right: usize, nodes: &[Node], heap: &mut BinaryHeap<MergeCandidate>| {
                let start = nodes[left].start;
                let end = nodes[right].end;
                if end - start <= self.max_piece_bytes
                    && let Some(&(_, score)) = self.piece_to_id.get(&text[start..end])
                {
                    heap.push(MergeCandidate {
                        score,
                        left,
                        right,
                        start,
                        end,
                    });
                }
            };

        for i in 0..nodes.len().saturating_sub(1) {
            try_push(i, i + 1, &nodes, &mut heap);
        }

        while let Some(cand) = heap.pop() {
            let l = cand.left;
            let r = cand.right;
            if !nodes[l].alive
                || !nodes[r].alive
                || nodes[l].next != Some(r)
                || nodes[l].start != cand.start
                || nodes[r].end != cand.end
            {
                continue;
            }
            let after = nodes[r].next;
            nodes[l].end = nodes[r].end;
            nodes[l].next = after;
            nodes[r].alive = false;
            if let Some(a) = after {
                nodes[a].prev = Some(l);
                try_push(l, a, &nodes, &mut heap);
            }
            if let Some(p) = nodes[l].prev {
                try_push(p, l, &nodes, &mut heap);
            }
        }

        let mut out = Vec::new();
        let mut cursor = Some(0usize);
        while let Some(idx) = cursor {
            let node = nodes[idx];
            let slice = &text[node.start..node.end];
            if let Some(&(id, _)) = self.piece_to_id.get(slice) {
                out.push(id);
            } else {
                self.push_fallback(slice, &mut out);
            }
            cursor = node.next;
        }
        out
    }
}

fn parse_byte_piece(piece: &str) -> Option<u8> {
    let bytes = piece.as_bytes();
    if bytes.len() == 6 && &bytes[0..3] == b"<0x" && bytes[5] == b'>' {
        let hex = std::str::from_utf8(&bytes[3..5]).ok()?;
        u8::from_str_radix(hex, 16).ok()
    } else {
        None
    }
}

fn parse_sentence_piece(data: &[u8]) -> Result<PieceEntry> {
    let mut piece = String::new();
    let mut score = 0.0f32;
    let mut ty = PieceType::Normal;
    let mut cur = ProtoCursor::new(data);
    while !cur.is_eof() {
        let (field, wire) = cur.read_tag()?;
        match (field, wire) {
            (1, 2) => {
                let raw = cur.read_bytes()?;
                piece = std::str::from_utf8(raw)
                    .map_err(|_| proto_err("non-UTF-8 SentencePiece piece"))?
                    .to_string();
            }
            (2, 5) => score = cur.read_f32()?,
            (3, 0) => {
                ty = match cur.read_varint()? {
                    1 => PieceType::Normal,
                    2 => PieceType::Unknown,
                    3 => PieceType::Control,
                    4 => PieceType::UserDefined,
                    5 => PieceType::Unused,
                    6 => PieceType::Byte,
                    _ => PieceType::Normal,
                };
            }
            (_, w) => cur.skip(w)?,
        }
    }
    Ok(PieceEntry { piece, score, ty })
}

fn parse_trainer_spec(
    data: &[u8],
    model_type: &mut ModelType,
    unk_id: &mut Option<i32>,
    eos_id: &mut Option<i32>,
    pad_id: &mut Option<i32>,
) -> Result<()> {
    let mut cur = ProtoCursor::new(data);
    while !cur.is_eof() {
        let (field, wire) = cur.read_tag()?;
        match (field, wire) {
            (3, 0) => {
                *model_type = match cur.read_varint()? {
                    1 => ModelType::Unigram,
                    2 => ModelType::Bpe,
                    3 => ModelType::Word,
                    4 => ModelType::Char,
                    other => {
                        return Err(proto_err(&format!(
                            "unsupported SentencePiece model_type {other}"
                        )));
                    }
                };
            }
            (40, 0) => *unk_id = Some(cur.read_varint()? as i32),
            (42, 0) => *eos_id = Some(cur.read_varint()? as i32),
            (43, 0) => *pad_id = Some(cur.read_varint()? as i32),
            (_, w) => cur.skip(w)?,
        }
    }
    Ok(())
}

fn parse_normalizer_spec(
    data: &[u8],
    add_dummy_prefix: &mut bool,
    remove_extra_whitespaces: &mut bool,
) -> Result<()> {
    let mut cur = ProtoCursor::new(data);
    while !cur.is_eof() {
        let (field, wire) = cur.read_tag()?;
        match (field, wire) {
            (3, 0) => *add_dummy_prefix = cur.read_varint()? != 0,
            (4, 0) => *remove_extra_whitespaces = cur.read_varint()? != 0,
            (_, w) => cur.skip(w)?,
        }
    }
    Ok(())
}

fn proto_err(msg: &str) -> PhoenixError {
    PhoenixError::InvalidInput(format!("Invalid SentencePiece tokenizer.model: {msg}"))
}

struct ProtoCursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> ProtoCursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.data.len()
    }

    fn read_varint(&mut self) -> Result<u64> {
        let mut value = 0u64;
        let mut shift = 0u32;
        for _ in 0..10 {
            let Some(&byte) = self.data.get(self.pos) else {
                return Err(proto_err("truncated varint"));
            };
            self.pos += 1;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
            shift += 7;
        }
        Err(proto_err("varint overflow"))
    }

    fn read_tag(&mut self) -> Result<(u32, u8)> {
        let raw = self.read_varint()?;
        let wire = (raw & 0x07) as u8;
        let field = u32::try_from(raw >> 3).map_err(|_| proto_err("field number overflow"))?;
        if field == 0 {
            return Err(proto_err("zero protobuf field number"));
        }
        Ok((field, wire))
    }

    fn read_bytes(&mut self) -> Result<&'a [u8]> {
        let len = usize::try_from(self.read_varint()?)
            .map_err(|_| proto_err("length-delimited field too large"))?;
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| proto_err("length overflow"))?;
        if end > self.data.len() {
            return Err(proto_err("truncated length-delimited field"));
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_f32(&mut self) -> Result<f32> {
        let end = self
            .pos
            .checked_add(4)
            .ok_or_else(|| proto_err("fixed32 overflow"))?;
        if end > self.data.len() {
            return Err(proto_err("truncated fixed32"));
        }
        let bytes: [u8; 4] = self.data[self.pos..end]
            .try_into()
            .map_err(|_| proto_err("truncated fixed32"))?;
        self.pos = end;
        Ok(f32::from_le_bytes(bytes))
    }

    fn skip(&mut self, wire: u8) -> Result<()> {
        match wire {
            0 => {
                self.read_varint()?;
                Ok(())
            }
            1 => {
                let end = self
                    .pos
                    .checked_add(8)
                    .ok_or_else(|| proto_err("fixed64 overflow"))?;
                if end > self.data.len() {
                    return Err(proto_err("truncated fixed64"));
                }
                self.pos = end;
                Ok(())
            }
            2 => {
                self.read_bytes()?;
                Ok(())
            }
            5 => {
                self.read_f32()?;
                Ok(())
            }
            _ => Err(proto_err(&format!("unsupported wire type {wire}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_varint(buf: &mut Vec<u8>, mut v: u64) {
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            buf.push(b);
            if v == 0 {
                break;
            }
        }
    }

    fn push_tag(buf: &mut Vec<u8>, field: u32, wire: u8) {
        push_varint(buf, (u64::from(field) << 3) | u64::from(wire));
    }

    fn push_len_bytes(buf: &mut Vec<u8>, field: u32, data: &[u8]) {
        push_tag(buf, field, 2);
        push_varint(buf, data.len() as u64);
        buf.extend_from_slice(data);
    }

    fn encode_piece(piece: &str, score: f32, ty: u64) -> Vec<u8> {
        let mut out = Vec::new();
        push_len_bytes(&mut out, 1, piece.as_bytes());
        push_tag(&mut out, 2, 5);
        out.extend_from_slice(&score.to_le_bytes());
        push_tag(&mut out, 3, 0);
        push_varint(&mut out, ty);
        out
    }

    fn build_model_proto(model_type: u64, pieces: &[(&str, f32, u64)]) -> Vec<u8> {
        let mut out = Vec::new();
        for &(p, score, ty) in pieces {
            push_len_bytes(&mut out, 1, &encode_piece(p, score, ty));
        }
        let mut spec = Vec::new();
        push_tag(&mut spec, 3, 0);
        push_varint(&mut spec, model_type);
        // SigLIP2 / Gemma convention: pad=0, eos=1, unk=3
        push_tag(&mut spec, 40, 0);
        push_varint(&mut spec, 3);
        push_tag(&mut spec, 42, 0);
        push_varint(&mut spec, 1);
        push_tag(&mut spec, 43, 0);
        push_varint(&mut spec, 0);
        push_len_bytes(&mut out, 2, &spec);
        out
    }

    #[test]
    fn unigram_encodes_lowercase_spiece_prefix_byte_fallback_and_padding() {
        // Piece types: 1=NORMAL, 2=UNKNOWN, 3=CONTROL, 6=BYTE
        let mut pieces: Vec<(String, f32, u64)> = vec![
            ("<pad>".into(), 0.0, 3),
            ("<eos>".into(), 0.0, 3),
            ("<bos>".into(), 0.0, 3),
            ("<unk>".into(), 0.0, 2),
            ("\u{2581}sun".into(), -1.0, 1),
            ("set".into(), -1.5, 1),
            ("\u{2581}sunset".into(), -0.4, 1),
            ("\u{2581}sky".into(), -1.2, 1),
            ("\u{2581}".into(), -5.0, 1),
        ];
        // Add byte fallback tokens for UTF-8 bytes of '✨' (0xE2, 0x9C, 0xA8).
        for b in [0xE2u8, 0x9Cu8, 0xA8u8] {
            pieces.push((format!("<0x{b:02X}>"), 0.0, 6));
        }
        let refs: Vec<(&str, f32, u64)> = pieces
            .iter()
            .map(|(p, s, t)| (p.as_str(), *s, *t))
            .collect();
        let proto = build_model_proto(1, &refs);
        let tok = SentencePieceTokenizer::from_protobuf_bytes(&proto).unwrap();
        assert_eq!(tok.model_type(), ModelType::Unigram);
        assert_eq!(tok.vocab_size(), pieces.len());
        assert_eq!(tok.eos_id(), 1);
        assert_eq!(tok.pad_id(), 0);

        // Lowercasing + whitespace normalization + higher-scoring whole word wins over split.
        let enc = tok.encode_siglip2("  SUNSET   Sky ");
        assert_eq!(enc.token_count, 3); // ▁sunset, ▁sky, <eos>
        assert_eq!(enc.input_ids[0], 6);
        assert_eq!(enc.input_ids[1], 7);
        assert_eq!(enc.input_ids[2], 1);
        assert_eq!(enc.attention_mask[..3], [1, 1, 1]);
        assert!(enc.input_ids[3..].iter().all(|&id| id == 0));
        assert!(enc.attention_mask[3..].iter().all(|&m| m == 0));

        // Unknown Unicode character falls back to <0xE2><0x9C><0xA8>.
        let fallback = tok.encode_siglip2("✨");
        assert_eq!(&fallback.input_ids[..5], &[8, 9, 10, 11, 1]);
        assert_eq!(fallback.token_count, 5);

        // Preserves newline and tab control characters rather than rewriting them to `▁`.
        assert_eq!(
            tok.normalize_siglip2("  A   B\nC\tD  "),
            "\u{2581}a\u{2581}b\nc\td"
        );
        assert_eq!(tok.normalize_siglip2("   \t\n  "), "");
    }

    #[test]
    fn bpe_merges_by_highest_score_truncates_to_63_plus_eos_and_pads_to_64() {
        let pieces = [
            ("<pad>", 0.0, 3),
            ("<eos>", 0.0, 3),
            ("<bos>", 0.0, 3),
            ("<unk>", 0.0, 2),
            ("\u{2581}", -10.0, 1),
            ("a", -9.0, 1),
            ("b", -9.0, 1),
            ("\u{2581}a", -2.0, 1),
            ("ab", -5.0, 1),
            ("\u{2581}ab", -1.0, 1),
        ];
        let proto = build_model_proto(2, &pieces);
        let tok = SentencePieceTokenizer::from_protobuf_bytes(&proto).unwrap();
        assert_eq!(tok.model_type(), ModelType::Bpe);

        // ▁ + a merges first (-2.0 > -5.0) -> ▁a + b -> ▁ab (-1.0) = id 9.
        let enc = tok.encode_siglip2("AB");
        assert_eq!(enc.token_count, 2);
        assert_eq!(enc.input_ids[0], 9);
        assert_eq!(enc.input_ids[1], 1);

        // Long input (> 63 tokens) truncates cleanly to 63 content tokens + <eos> at index 63.
        let long_text = "a ".repeat(100);
        let long_enc = tok.encode_siglip2(&long_text);
        assert_eq!(long_enc.token_count, MAX_SEQ_LEN);
        assert_eq!(long_enc.input_ids[MAX_SEQ_LEN - 1], 1);
        assert!(
            long_enc.input_ids[..MAX_SEQ_LEN - 1]
                .iter()
                .all(|&id| id == 7)
        );
        assert!(long_enc.attention_mask.iter().all(|&m| m == 1));
    }

    #[test]
    fn malformed_protobuf_is_rejected_cleanly() {
        assert!(SentencePieceTokenizer::from_protobuf_bytes(&[]).is_err());
        // Truncated varint
        assert!(SentencePieceTokenizer::from_protobuf_bytes(&[0x80, 0x80]).is_err());
        // Invalid wire type 3 (deprecated start-group)
        assert!(SentencePieceTokenizer::from_protobuf_bytes(&[(1 << 3) | 3]).is_err());
        // Truncated length-delimited field
        assert!(SentencePieceTokenizer::from_protobuf_bytes(&[(1 << 3) | 2, 10, b'a']).is_err());
        // Zero field number
        assert!(SentencePieceTokenizer::from_protobuf_bytes(&[0x00]).is_err());
        // Valid outer protobuf with zero pieces
        let mut no_pieces = Vec::new();
        push_len_bytes(&mut no_pieces, 2, &[]);
        assert!(SentencePieceTokenizer::from_protobuf_bytes(&no_pieces).is_err());
    }
}
