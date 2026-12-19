//! 선택한 컬럼만 뽑아내는 순수 로직: 새 문서로 추출, 클립보드 TSV, 고유값.
//! egui도 `Document`도 모른다.
//!
//! **원칙: 행마다 `String`을 만들지 않는다.** 뷰 모드의 수 GB 파일이 대상이라
//! 셀은 mmap에서 빌린 바이트로 다루고, 따옴표 안에 따옴표가 있는 셀처럼 표시값이
//! 원본 바이트와 다를 때만 디코딩한다. 행끼리 독립이므로 rayon으로 나눈다.

use crate::index::LineIndex;
use crate::parse::{decode_line, field_slice, Encoding};
use crate::save::encode_bytes;
use rayon::prelude::*;
use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;

/// 한 번에 처리할 행 수(rayon 작업 단위).
const CHUNK: usize = 16 * 1024;

/// 행의 출처.
pub enum Rows<'a> {
    File { bytes: &'a [u8], offsets: &'a [u64], total: u64, enc: Encoding },
    /// 편집 버퍼(항상 UTF-8, 개행 없음).
    Lines(&'a [String]),
}

/// 처리할 행과 순서. 화면에 보이는 것(필터·정렬)을 그대로 따르기 위한 것이다.
pub enum RowSet<'a> {
    Range(Range<usize>),
    List(&'a [u32]),
}

impl RowSet<'_> {
    pub fn len(&self) -> usize {
        match self {
            RowSet::Range(r) => r.len(),
            RowSet::List(l) => l.len(),
        }
    }

    pub fn get(&self, i: usize) -> usize {
        match self {
            RowSet::Range(r) => r.start + i,
            RowSet::List(l) => l[i] as usize,
        }
    }
}

/// 새 문서의 내용: 바이트와 줄 시작 offset.
pub struct Built {
    pub bytes: Vec<u8>,
    pub offsets: Vec<u64>,
}

/// 고유값 하나: 셀들을 `\n`으로 이은 키, 처음 나온 순번, 개수. 셀에는 `\n`이 있을
/// 수 없으므로(행이 `\n`으로 나뉜다) 이어도 서로 다른 조합이 섞이지 않는다.
type Distinct<'a> = (Cow<'a, [u8]>, (u32, u64));

pub struct Table<'a> {
    rows: Rows<'a>,
    delim: u8,
    /// 셀 바이트를 그대로 잘라 써도 되는가. 아니면 행째 디코딩한다.
    direct: bool,
    /// `cells`가 돌려주는 바이트의 인코딩. `direct`면 파일 인코딩, 아니면 UTF-8.
    cell_enc: Encoding,
}

impl<'a> Table<'a> {
    pub fn new(rows: Rows<'a>, delim: u8) -> Self {
        let enc = match rows {
            Rows::File { enc, .. } => enc,
            Rows::Lines(_) => Encoding::Utf8,
        };
        let direct = delim.is_ascii()
            && match enc {
                Encoding::Utf8 => true,
                // 둘째 바이트가 ASCII 글자와 겹친다. 구분자가 글자면 경계를 믿을 수 없다.
                Encoding::Cp949 => !delim.is_ascii_alphabetic(),
                Encoding::Utf16Le | Encoding::Utf16Be => false,
            };
        let cell_enc = if direct { enc } else { Encoding::Utf8 };
        Table { rows, delim, direct, cell_enc }
    }

    /// 한 행에서 `cols`의 **표시값**(인용을 벗긴 값)을 차례로 넘긴다. 없는 행이나
    /// 없는 컬럼은 빈 값이다.
    fn cells(&self, row: usize, cols: &[usize], mut f: impl FnMut(Cow<'a, [u8]>)) {
        let empty: &'a [u8] = b"";
        let raw: &'a [u8] = match &self.rows {
            Rows::Lines(l) => l.get(row).map_or(empty, |s| s.as_bytes()),
            Rows::File { bytes, offsets, total, .. } => LineIndex::range_in(offsets, *total, row)
                .and_then(|(s, e)| bytes.get(s as usize..e as usize))
                .unwrap_or(empty),
        };
        // BOM은 `decode_line`이 행 단위로 벗긴다. 바이트로 자르면 첫 셀에 남는다.
        if self.direct && encoding_rs::Encoding::for_bom(raw).is_none() {
            let end = raw.iter().rposition(|b| !matches!(b, b'\r' | b'\n')).map_or(0, |p| p + 1);
            let line = &raw[..end];
            for &c in cols {
                f(self.direct_cell(field_slice(line, self.delim, c).unwrap_or(empty)));
            }
            return;
        }
        let enc = match self.rows {
            Rows::File { enc, .. } => enc,
            Rows::Lines(_) => Encoding::Utf8,
        };
        let text = decode_line(raw, enc);
        let line = text.trim_end_matches(['\r', '\n']);
        for &c in cols {
            let cell = field_slice(line.as_bytes(), self.delim, c).unwrap_or(b"");
            let cell = String::from_utf8_lossy(cell);
            let shown = crate::find::cell_display(&cell, self.delim);
            f(Cow::Owned(encode_bytes(&shown, self.cell_enc)));
        }
    }

    fn direct_cell(&self, raw: &'a [u8]) -> Cow<'a, [u8]> {
        match raw {
            [b'"', inner @ .., b'"'] if memchr::memchr(b'"', inner).is_none() => {
                Cow::Borrowed(inner)
            }
            [b'"', ..] => {
                let text = self.decode(raw);
                let shown = crate::find::cell_display(&text, self.delim);
                Cow::Owned(encode_bytes(&shown, self.cell_enc))
            }
            _ => Cow::Borrowed(raw),
        }
    }

    fn decode<'b>(&self, cell: &'b [u8]) -> Cow<'b, str> {
        match self.cell_enc {
            Encoding::Cp949 => encoding_rs::EUC_KR.decode_without_bom_handling(cell).0,
            _ => String::from_utf8_lossy(cell),
        }
    }

    /// 클립보드용 TSV. `edit::cells_to_tsv`와 같은 형식(행 `\n`, 열 `\t`, 인용 없음).
    pub fn tsv(&self, rows: &RowSet, cols: &[usize]) -> String {
        let parts: Vec<String> = chunks(rows.len())
            .map(|r| {
                let mut out = String::new();
                for i in r {
                    if i > 0 {
                        out.push('\n');
                    }
                    let mut first = true;
                    self.cells(rows.get(i), cols, |cell| {
                        if !std::mem::take(&mut first) {
                            out.push('\t');
                        }
                        out.push_str(&self.decode(&cell));
                    });
                }
                out
            })
            .collect();
        parts.concat()
    }

    /// 선택한 컬럼만 담은 새 문서 내용. `header`가 있으면 그 행을 맨 앞에 둔다.
    pub fn project(
        &self,
        header: Option<usize>,
        rows: &RowSet,
        cols: &[usize],
        enc: Encoding,
        newline: &str,
    ) -> Built {
        let h = usize::from(header.is_some());
        self.build(rows.len() + h, enc, newline, |i, out| {
            let row = if i < h { header.unwrap_or(0) } else { rows.get(i - h) };
            let mut first = true;
            self.cells(row, cols, |cell| {
                if !std::mem::take(&mut first) {
                    out.push(self.delim);
                }
                push_quoted(out, &cell, self.delim);
            });
        })
    }

    /// 선택한 컬럼의 고유값(2개 이상이면 **고유한 조합**)을 처음 나온 순서로 담은
    /// 새 문서 내용. `count_name`이 있으면 마지막 컬럼에 개수를 붙이고 헤더에는 그
    /// 이름을 쓴다. 비교 대상은 화면 표시값이며 대소문자와 공백을 구분한다.
    pub fn unique(
        &self,
        header: Option<usize>,
        rows: &RowSet,
        cols: &[usize],
        count_name: Option<&str>,
        enc: Encoding,
        newline: &str,
    ) -> Built {
        let found = self.distinct(rows, cols);
        let count_name = count_name.map(|n| encode_bytes(n, self.cell_enc));
        let h = usize::from(header.is_some());
        self.build(found.len() + h, enc, newline, |i, out| {
            if let (true, Some(row)) = (i < h, header) {
                self.cells(row, cols, |cell| {
                    push_quoted(out, &cell, self.delim);
                    out.push(self.delim);
                });
                match &count_name {
                    Some(n) => push_quoted(out, n, self.delim),
                    None => {
                        out.pop();
                    }
                }
                return;
            }
            let (key, (_, n)) = &found[i - h];
            for (k, cell) in key.split(|&b| b == b'\n').enumerate() {
                if k > 0 {
                    out.push(self.delim);
                }
                push_quoted(out, cell, self.delim);
            }
            if count_name.is_some() {
                out.push(self.delim);
                out.extend_from_slice(n.to_string().as_bytes());
            }
        })
    }

    /// 스레드마다 해시로 나눈 작은 맵들을 만든 뒤, 같은 조각끼리 병렬로 합친다.
    /// 맵 하나로 합치면 값이 전부 다른 컬럼(id 등)에서 합치기가 단일 스레드가 된다.
    fn distinct(&self, rows: &RowSet, cols: &[usize]) -> Vec<Distinct<'a>> {
        const SHARDS: usize = 64;
        type Map<'a> = HashMap<Cow<'a, [u8]>, (u32, u64)>;
        let hasher = std::collections::hash_map::RandomState::new();
        let locals: Vec<Vec<Map<'a>>> = chunks(rows.len())
            .fold(
                || (0..SHARDS).map(|_| Map::new()).collect::<Vec<_>>(),
                |mut maps, r| {
                    let mut joined: Vec<u8> = Vec::new();
                    for i in r {
                        // 컬럼이 하나면 파일 바이트를 그대로 키로 빌린다.
                        let mut single: Cow<'a, [u8]> = Cow::Borrowed(b"");
                        joined.clear();
                        let mut k = 0;
                        self.cells(rows.get(i), cols, |cell| {
                            if cols.len() == 1 {
                                single = cell;
                            } else {
                                if k > 0 {
                                    joined.push(b'\n');
                                }
                                joined.extend_from_slice(&cell);
                            }
                            k += 1;
                        });
                        let key: &[u8] = if cols.len() == 1 { &single } else { &joined };
                        use std::hash::BuildHasher;
                        let map = &mut maps[hasher.hash_one(key) as usize % SHARDS];
                        match map.get_mut(key) {
                            Some((first, n)) => {
                                *first = (*first).min(i as u32);
                                *n += 1;
                            }
                            None => {
                                let key =
                                    if cols.len() == 1 { single } else { Cow::Owned(joined.clone()) };
                                map.insert(key, (i as u32, 1));
                            }
                        }
                    }
                    maps
                },
            )
            .collect();
        let mut by_shard: Vec<Vec<Map<'a>>> = (0..SHARDS).map(|_| Vec::new()).collect();
        for maps in locals {
            for (shard, m) in by_shard.iter_mut().zip(maps) {
                shard.push(m);
            }
        }
        let mut out: Vec<Distinct<'a>> = by_shard
            .into_par_iter()
            .map(|maps| {
                let mut maps = maps.into_iter();
                let mut all = maps.next().unwrap_or_default();
                for m in maps {
                    for (key, (first, n)) in m {
                        let e = all.entry(key).or_insert((first, 0));
                        e.0 = e.0.min(first);
                        e.1 += n;
                    }
                }
                all.into_iter().collect::<Vec<_>>()
            })
            .flatten_iter()
            .collect();
        out.par_sort_unstable_by_key(|(_, (first, _))| *first);
        out
    }

    /// `write(i, out)`가 `cell_enc`로 쓴 행 n개를 이어 붙인다(필요하면 `enc`로 변환).
    fn build(
        &self,
        n: usize,
        enc: Encoding,
        newline: &str,
        write: impl Fn(usize, &mut Vec<u8>) + Sync,
    ) -> Built {
        let nl = encode_bytes(newline, enc);
        let parts: Vec<(Vec<u8>, Vec<usize>)> = chunks(n)
            .map(|r| {
                let mut out = Vec::new();
                let mut starts = Vec::with_capacity(r.len());
                let mut row = Vec::new();
                for i in r {
                    starts.push(out.len());
                    if enc == self.cell_enc {
                        write(i, &mut out);
                    } else {
                        row.clear();
                        write(i, &mut row);
                        out.extend_from_slice(&encode_bytes(&self.decode(&row), enc));
                    }
                    out.extend_from_slice(&nl);
                }
                (out, starts)
            })
            .collect();
        let mut bytes = Vec::with_capacity(parts.iter().map(|(b, _)| b.len()).sum());
        let mut offsets = Vec::with_capacity(n);
        for (part, starts) in parts {
            let base = bytes.len();
            offsets.extend(starts.into_iter().map(|s| (base + s) as u64));
            bytes.extend_from_slice(&part);
        }
        Built { bytes, offsets }
    }
}

/// `0..n`을 `CHUNK`씩 나눈 병렬 반복자(순서 보존).
fn chunks(n: usize) -> impl IndexedParallelIterator<Item = Range<usize>> {
    (0..n.div_ceil(CHUNK)).into_par_iter().map(move |c| c * CHUNK..((c + 1) * CHUNK).min(n))
}

/// 셀 값을 CSV 규칙으로 인용해 덧붙인다(`parquet::quote_cell`의 바이트 판).
fn push_quoted(out: &mut Vec<u8>, cell: &[u8], delim: u8) {
    let special = memchr::memchr3(delim, b'"', b'\r', cell).is_some()
        || memchr::memchr(b'\n', cell).is_some();
    if !special {
        out.extend_from_slice(cell);
        return;
    }
    out.push(b'"');
    for &b in cell {
        if b == b'"' {
            out.push(b'"');
        }
        out.push(b);
    }
    out.push(b'"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::split_fields;

    const ENCS: [Encoding; 4] =
        [Encoding::Utf8, Encoding::Cp949, Encoding::Utf16Le, Encoding::Utf16Be];

    /// 여러 청크에 걸치고 인용·빈 셀·짧은 행이 섞인 문서.
    fn sample() -> Vec<String> {
        let kinds = [
            "서울,a,1",
            "\"서울\",\"a\",2",
            "\"x,y\",b,3",
            "\"q\"\"q\",,4",
            "부산",
            "",
            "\"ab\"c,a,5",
            "서울, a,6",
        ];
        let mut v = vec!["시,\"k,ey\",n".to_owned()];
        v.extend((0..CHUNK * 2 + 37).map(|i| kinds[(i * i + i / 7) % kinds.len()].to_owned()));
        v
    }

    fn file(lines: &[String], enc: Encoding) -> (Vec<u8>, Vec<u64>) {
        let (mut b, mut o) = (Vec::new(), Vec::new());
        for l in lines {
            o.push(b.len() as u64);
            b.extend(encode_bytes(l, enc));
            b.extend(encode_bytes("\r\n", enc));
        }
        (b, o)
    }

    fn shown(line: &str, cols: &[usize]) -> Vec<String> {
        let f = split_fields(line, b',');
        cols.iter().map(|&c| f.get(c).cloned().unwrap_or_default()).collect()
    }

    /// 결과 문서를 줄 단위 셀로 되읽는다(offset이 줄 시작과 맞는지도 본다).
    fn read(b: &Built, enc: Encoding, cols: usize) -> Vec<Vec<String>> {
        (0..b.offsets.len())
            .map(|i| {
                let s = b.offsets[i] as usize;
                let e = b.offsets.get(i + 1).map_or(b.bytes.len(), |&e| e as usize);
                let line = decode_line(&b.bytes[s..e], enc);
                let line = line.strip_suffix('\n').expect("행은 개행으로 끝난다");
                let mut f = split_fields(line, b',');
                f.resize(f.len().max(cols), String::new());
                f
            })
            .collect()
    }

    fn each_table(lines: &[String], mut f: impl FnMut(&Table, Encoding)) {
        for enc in ENCS {
            let (bytes, offsets) = file(lines, enc);
            let total = bytes.len() as u64;
            f(&Table::new(Rows::File { bytes: &bytes, offsets: &offsets, total, enc }, b','), enc);
            f(&Table::new(Rows::Lines(lines), b','), enc);
        }
    }

    #[test]
    fn project_keeps_selected_columns_and_order() {
        let lines = sample();
        let list: Vec<u32> = (1..lines.len() as u32).rev().step_by(3).collect();
        for cols in [vec![0], vec![1], vec![0, 2], vec![0, 1, 2], vec![1, 9]] {
            each_table(&lines, |t, enc| {
                for rows in [RowSet::Range(1..lines.len()), RowSet::List(&list)] {
                    let got = read(&t.project(Some(0), &rows, &cols, enc, "\n"), enc, cols.len());
                    let want: Vec<_> = std::iter::once(0)
                        .chain((0..rows.len()).map(|i| rows.get(i)))
                        .map(|r| shown(&lines[r], &cols))
                        .collect();
                    assert!(got == want, "{enc:?} {cols:?}");
                }
            });
        }
    }

    #[test]
    fn unique_matches_naive_scan() {
        let lines = sample();
        for cols in [vec![0], vec![1], vec![0, 1], vec![0, 1, 2]] {
            let mut want: Vec<(Vec<String>, u64)> = Vec::new();
            for l in &lines[1..] {
                let key = shown(l, &cols);
                match want.iter_mut().find(|(k, _)| *k == key) {
                    Some((_, n)) => *n += 1,
                    None => want.push((key, 1)),
                }
            }
            each_table(&lines, |t, enc| {
                let rows = RowSet::Range(1..lines.len());
                let plain = read(&t.unique(Some(0), &rows, &cols, None, enc, "\n"), enc, cols.len());
                let keys = want.iter().map(|(k, _)| k.clone());
                let expect: Vec<_> = std::iter::once(shown(&lines[0], &cols)).chain(keys).collect();
                assert!(plain == expect, "{enc:?} {cols:?}");

                let counted = t.unique(None, &rows, &cols, Some("개수"), enc, "\n");
                let expect: Vec<_> = want
                    .iter()
                    .map(|(k, n)| [k.clone(), vec![n.to_string()]].concat())
                    .collect();
                assert!(read(&counted, enc, cols.len() + 1) == expect, "{enc:?} {cols:?}");
            });
        }
    }

    /// 셀을 이어 만든 키가 서로 다른 조합을 합치면 안 된다.
    #[test]
    fn unique_pairs_do_not_merge_across_the_boundary() {
        let lines: Vec<String> = ["a,bc", "ab,c", ",abc", "abc,"].map(String::from).to_vec();
        let t = Table::new(Rows::Lines(&lines), b',');
        assert_eq!(t.unique(None, &RowSet::Range(0..4), &[0, 1], None, Encoding::Utf8, "\n").offsets.len(), 4);
    }

    #[test]
    fn unique_header_gets_the_count_name() {
        let lines: Vec<String> = ["city,n", "x,1", "x,2"].map(String::from).to_vec();
        let t = Table::new(Rows::Lines(&lines), b',');
        let b = t.unique(Some(0), &RowSet::Range(1..3), &[0], Some("개수"), Encoding::Utf8, "\n");
        assert_eq!(String::from_utf8(b.bytes).unwrap(), "city,개수\nx,2\n");
    }

    #[test]
    fn tsv_matches_cells_to_tsv() {
        let lines = sample();
        let want = crate::edit::cells_to_tsv(&lines, 1, 0, lines.len() - 1, 1, b',');
        each_table(&lines, |t, enc| {
            assert!(t.tsv(&RowSet::Range(1..lines.len()), &[0, 1]) == want, "{enc:?}");
        });
    }

    /// 깨진 바이트도 그대로 옮긴다(디코딩을 거치면 U+FFFD로 바뀐다).
    #[test]
    fn project_preserves_invalid_bytes() {
        let bytes = b"\xb0,\"\xff\"\n";
        let t = Table::new(
            Rows::File { bytes, offsets: &[0], total: 6, enc: Encoding::Utf8 },
            b',',
        );
        let b = t.project(None, &RowSet::Range(0..1), &[1, 0], Encoding::Utf8, "\n");
        assert_eq!(b.bytes, b"\xff,\xb0\n");
    }

    /// 파일 첫머리 BOM은 첫 셀 값이 아니다.
    #[test]
    fn bom_is_not_part_of_the_first_cell() {
        let bytes = "\u{feff}\"a\",b\na,b\n".as_bytes();
        let t = Table::new(
            Rows::File { bytes, offsets: &[0, 9], total: bytes.len() as u64, enc: Encoding::Utf8 },
            b',',
        );
        let b = t.unique(None, &RowSet::Range(0..2), &[0], None, Encoding::Utf8, "\n");
        assert_eq!(b.bytes, b"a\n");
    }
}
