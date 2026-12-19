use crate::index::LineIndex;
use crate::parse::{self, Encoding};
use crate::source::Source;
use rayon::prelude::*;
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKind {
    Text,
    Number,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortDir {
    Asc,
    Desc,
}

/// 다중 컬럼 정렬의 한 기준: 어떤 컬럼을 어떤 종류/방향으로 정렬할지.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SortSpec {
    pub col: usize,
    pub kind: SortKind,
    pub dir: SortDir,
    /// 문자 정렬에서 대소문자 무시(case-insensitive) 여부. true면 ASCII 대문자를
    /// 소문자로 접어 비교(A와 a를 같게). 숫자 정렬에선 무시된다.
    pub ci: bool,
}

/// 다중 정렬 최대 기준 수(UI 상한). 4개면 대부분의 실사용을 커버한다.
pub const MAX_KEYS: usize = 4;

/// 문자 키에 인라인으로 담는 접두부 바이트 수. 앞 8바이트를 u64 하나로 pack해
/// 정수 비교 한 번으로 대소를 가른다. 8바이트가 완전히 같은 행들만 다음
/// 8바이트로 다시 비교한다(`sort_ties`).
///
/// u128(16B) 대신 u64(8B)를 쓰는 이유: 정렬 배열 크기가 절반이 되어(수억 행
/// 규모에서 GB 단위 차이) 캐시 효율이 크게 올라 정렬 자체가 빨라진다. 8바이트
/// prefix로도 대부분의 실데이터 컬럼은 앞부분에서 대소가 갈린다.
const PREFIX_LEN: usize = 8;

/// 정렬가능한 고정 크기 정수 키. 문자/숫자 모두 u64 하나로 표현해 정렬 배열을
/// 작게 유지한다(파싱/할당 없음).
///
/// - **문자**: 필드 앞 8바이트를 big-endian으로 pack. big-endian이라 정수 대소 =
///   바이트 사전식 순서(앞 글자가 상위 비트). 짧은 필드는 뒤를 0으로 패딩 →
///   "짧은 게 먼저"(ab < abc)가 자동 성립.
/// - **숫자**: f64를 "정렬가능 u64"로 변환(부호비트 트릭). 비수치/빈값은 최댓값
///   (맨 뒤)인 NUM_INVALID.
type Key = u64;

/// 숫자 정렬에서 비수치/빈값/컬럼 없음을 나타내는 키. 항상 최댓값이라 오름차순에서
/// 맨 뒤로 간다. (유효 숫자의 정렬키는 f64_sortable 특성상 절대 u64::MAX가 되지
/// 않으므로 — INFINITY도 0xFFF0...< MAX — 충돌하지 않는다.)
const NUM_INVALID: Key = Key::MAX;

/// 문자 필드 바이트 → big-endian pack u64 키(앞 8바이트).
/// `ci`(case-insensitive)면 ASCII 대문자(A-Z)를 소문자로 접어 대소문자를 같게
/// 취급한다. 비-ASCII(한글 등 UTF-8 멀티바이트)는 그대로 두므로, ASCII 대소문자
/// 구분만 무시하는 실용적 동작(대부분의 실데이터 요구를 충족).
pub(crate) fn text_key(field: &[u8], ci: bool) -> Key {
    let mut buf = [0u8; PREFIX_LEN];
    let n = field.len().min(PREFIX_LEN);
    buf[..n].copy_from_slice(&field[..n]);
    if ci {
        for b in buf[..n].iter_mut() {
            b.make_ascii_lowercase();
        }
    }
    Key::from_be_bytes(buf)
}

/// f64 → 정렬가능한 u64 비트패턴. IEEE754는 부호비트가 켜지면(음수) 비트열이
/// 역순이 되므로, 양수는 최상위 비트를 세우고 음수는 전 비트를 뒤집으면
/// 부호 없는 정수 비교가 원래 f64 대소와 일치한다(NaN은 total order 기준).
fn f64_sortable(v: f64) -> u64 {
    let bits = v.to_bits();
    if bits & (1 << 63) != 0 {
        // 음수(부호비트 1): 전 비트 반전.
        !bits
    } else {
        // 양수/0: 부호비트만 세움.
        bits | (1 << 63)
    }
}

/// 숫자 필드 바이트 → 키. 파싱 성공하면 정렬가능 u64, 실패(비수치/빈값)면
/// NUM_INVALID(최댓값, 맨 뒤).
pub(crate) fn number_key(field: &[u8]) -> Key {
    // 앞뒤 공백 제거 후 f64 파싱. field는 raw 바이트라 str로 본 뒤 파싱.
    let s = match std::str::from_utf8(field) {
        Ok(s) => s.trim(),
        Err(_) => return NUM_INVALID,
    };
    match s.parse::<f64>() {
        Ok(v) => f64_sortable(v),
        Err(_) => NUM_INVALID,
    }
}

/// 백그라운드에서 도는 정렬 작업의 공유 상태. UI는 매 프레임 이 상태를 폴링해
/// 진행률 바를 그리고, `result`가 채워지면 permutation을 가져간다.
struct SortShared {
    /// 키 추출이 처리한 데이터 행 수(진행률 분자).
    rows_done: AtomicU64,
    /// 전체 데이터 행 수(진행률 분모).
    total_rows: u64,
    /// 정렬까지 끝나 permutation이 준비되면 Some.
    result: Mutex<Option<Vec<u32>>>,
    /// 작업 완료(성공/취소 무관) 플래그.
    finished: AtomicBool,
    /// 호출측이 핸들을 버렸다(새 정렬로 교체 등). 워커는 다음 청크 경계에서
    /// 이 플래그를 보고 빠져나온다 — 안 그러면 큰 파일에서 정렬 버튼을 연달아
    /// 누를 때 버려진 전체 스캔이 CPU를 나눠 먹으며 끝까지 돈다.
    cancel: AtomicBool,
}

/// 백그라운드 정렬 작업 핸들. UI가 소유하며 진행률 폴링 + 결과 수거에 쓴다.
pub struct SortJob {
    shared: Arc<SortShared>,
    handle: Option<std::thread::JoinHandle<()>>,
    /// 완료 후 SortState 구성용. 다중 정렬이면 1차 기준(화살표 표시용).
    pub col: usize,
    pub kind: SortKind,
    pub dir: SortDir,
    /// 다중 정렬 기준(2개 이상이면 다중). 단일이면 비어 있다.
    pub specs: Vec<SortSpec>,
}

/// 핸들이 버려지면 워커에 취소를 알린다. join은 하지 않는다 — UI 스레드에서
/// 드롭되므로 스캔이 끝날 때까지 화면이 멈추면 안 된다. 스레드는 다음 청크
/// 경계에서 스스로 빠져나와 정리된다.
impl Drop for SortJob {
    fn drop(&mut self) {
        self.shared.cancel.store(true, Ordering::Relaxed);
    }
}

impl SortJob {
    /// 진행률 0.0~1.0. total이 0이면 1.0.
    pub fn progress(&self) -> f32 {
        let total = self.shared.total_rows;
        if total == 0 {
            return 1.0;
        }
        let done = self.shared.rows_done.load(Ordering::Relaxed);
        (done as f32 / total as f32).clamp(0.0, 1.0)
    }

    pub fn is_finished(&self) -> bool {
        self.shared.finished.load(Ordering::Relaxed)
    }

    /// 완료됐으면 permutation을 꺼낸다(한 번만). 미완료면 None.
    pub fn take_result(&mut self) -> Option<Vec<u32>> {
        if !self.is_finished() {
            return None;
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        self.shared.result.lock().unwrap().take()
    }
}

/// 정렬을 백그라운드 스레드에서 시작한다. UI를 막지 않으며 진행률을 폴링할 수
/// 있다. ctx는 진행 중 화면 갱신을 요청하는 데 쓴다.
#[allow(clippy::too_many_arguments)]
pub fn spawn_sort(
    source: Arc<Source>,
    index: LineIndex,
    enc: Encoding,
    delim: u8,
    col: usize,
    data_start: usize,
    kind: SortKind,
    dir: SortDir,
    ci: bool,
    ctx: egui::Context,
) -> SortJob {
    let total_rows = (index.line_count().saturating_sub(data_start)) as u64;
    let shared = Arc::new(SortShared {
        rows_done: AtomicU64::new(0),
        total_rows,
        result: Mutex::new(None),
        finished: AtomicBool::new(false),
        cancel: AtomicBool::new(false),
    });

    let shared_bg = shared.clone();
    let handle = std::thread::spawn(move || {
        let progress = {
            let shared = shared_bg.clone();
            let ctx = ctx.clone();
            move |n: usize| {
                shared.rows_done.fetch_add(n as u64, Ordering::Relaxed);
                ctx.request_repaint();
                !shared.cancel.load(Ordering::Relaxed)
            }
        };
        let perm = extract_and_sort(
            &source,
            &index,
            enc,
            delim,
            col,
            data_start,
            kind,
            dir,
            ci,
            Some(&progress),
        );
        // 진행률을 100%로 마무리.
        shared_bg
            .rows_done
            .store(shared_bg.total_rows, Ordering::Relaxed);
        *shared_bg.result.lock().unwrap() = Some(perm);
        shared_bg.finished.store(true, Ordering::Relaxed);
        ctx.request_repaint();
    });

    SortJob {
        shared,
        handle: Some(handle),
        col,
        kind,
        dir,
        specs: Vec::new(),
    }
}

/// 다중 컬럼 정렬을 백그라운드에서 시작한다. specs는 1차→N차 우선순위.
/// SortJob의 col/kind/dir은 1차 기준(헤더 화살표 표시용).
pub fn spawn_multi_sort(
    source: Arc<Source>,
    index: LineIndex,
    enc: Encoding,
    delim: u8,
    specs: Vec<SortSpec>,
    data_start: usize,
    ctx: egui::Context,
) -> SortJob {
    let total_rows = (index.line_count().saturating_sub(data_start)) as u64;
    let shared = Arc::new(SortShared {
        rows_done: AtomicU64::new(0),
        total_rows,
        result: Mutex::new(None),
        finished: AtomicBool::new(false),
        cancel: AtomicBool::new(false),
    });
    // 1차 기준(비었으면 기본값 — 호출측이 빈 specs로 부르지 않도록 보장).
    let first = specs.first().copied().unwrap_or(SortSpec {
        col: 0,
        kind: SortKind::Text,
        dir: SortDir::Asc,
        ci: true,
    });

    let shared_bg = shared.clone();
    let specs_bg = specs.clone();
    let handle = std::thread::spawn(move || {
        let progress = {
            let shared = shared_bg.clone();
            let ctx = ctx.clone();
            move |n: usize| {
                shared.rows_done.fetch_add(n as u64, Ordering::Relaxed);
                ctx.request_repaint();
                !shared.cancel.load(Ordering::Relaxed)
            }
        };
        let perm = extract_and_multi_sort(
            &source,
            &index,
            enc,
            delim,
            &specs_bg,
            data_start,
            Some(&progress),
        );
        shared_bg
            .rows_done
            .store(shared_bg.total_rows, Ordering::Relaxed);
        *shared_bg.result.lock().unwrap() = Some(perm);
        shared_bg.finished.store(true, Ordering::Relaxed);
        ctx.request_repaint();
    });

    SortJob {
        shared,
        handle: Some(handle),
        col: first.col,
        kind: first.kind,
        dir: first.dir,
        specs,
    }
}

/// 정렬 중인 한 행: (지금 비교 중인 구간의 키, 논리 행번호).
type Entry = (Key, u32);

/// 순차 처리 단위. 큰 청크를 순서대로 훑어 mmap prefetch를 살린다.
const CHUNK: usize = 64 * 1024;

/// 키가 같은 행이 이보다 적으면 셀을 한꺼번에 꺼내 통째로 비교한다. 많으면
/// 8바이트씩 키를 다시 만든다(셀을 전부 들고 있지 않아 메모리가 늘지 않는다).
const SMALL_RUN: usize = 4096;

/// 모든 정렬 경로(단일/다중, 전체/필터 결과, 파일/편집 버퍼)의 공통 본체.
/// `row_at(0..n)`이 주는 논리 행번호를 `specs` 순서로 정렬해 돌려준다.
///
/// 비교 대상은 **셀 값 전체**다(`cell`이 주는 화면 표시값). 앞 8바이트만으로
/// 끝내면 긴 주소처럼 앞부분이 같은 값들이 뒤섞인다.
///
/// # 순서
/// - 값이 완전히 같으면 다음 기준으로, 끝까지 같으면 원본 행 순서로.
/// - 숫자 기준에서 비수치/빈값은 방향과 무관하게 맨 뒤.
///
/// # 성능
/// 셀을 들고 있지 않고 행당 (8바이트 키, 행번호)만 정렬한다. 키가 같은 묶음만
/// 다음 8바이트(또는 다음 기준)로 키를 새로 만들어 다시 정렬하므로, 셀을 다시
/// 읽는 횟수가 비교 횟수가 아니라 행 수에 비례한다.
///
/// `progress`가 `false`를 돌려주면 취소로 보고 빈 결과를 준다.
fn sort_rows<'a, C>(
    n: usize,
    row_at: impl Fn(usize) -> u32 + Sync,
    specs: &[SortSpec],
    cell: C,
    progress: Option<&(dyn Fn(usize) -> bool + Sync)>,
) -> Vec<u32>
where
    C: Fn(u32, usize) -> Cow<'a, [u8]> + Sync,
{
    let Some(&first) = specs.first() else { return Vec::new() };
    let mut keyed: Vec<Entry> = vec![(0, 0); n];
    let cancelled = AtomicBool::new(false);
    keyed.par_chunks_mut(CHUNK).enumerate().for_each(|(ci, chunk)| {
        // 취소는 청크 경계에서만 확인한다(행마다 원자값을 읽지 않는다).
        if cancelled.load(Ordering::Relaxed) {
            return;
        }
        for (j, slot) in chunk.iter_mut().enumerate() {
            let row = row_at(ci * CHUNK + j);
            *slot = (key_at(&cell(row, first.col), first, 0), row);
        }
        if progress.is_some_and(|p| !p(chunk.len())) {
            cancelled.store(true, Ordering::Relaxed);
        }
    });
    if cancelled.load(Ordering::Relaxed) {
        return Vec::new();
    }
    keyed.par_sort_unstable();
    sort_ties(&mut keyed, specs, 0, 0, &cell);
    keyed.into_iter().map(|(_, row)| row).collect()
}

/// `specs[si]`의 `depth`바이트 구간 키로 이미 정렬된 `run`에서, 키가 같은
/// 묶음마다 그다음 구간으로 마저 정렬한다.
fn sort_ties<'a, C>(run: &mut [Entry], specs: &[SortSpec], si: usize, depth: usize, cell: &C)
where
    C: Fn(u32, usize) -> Cow<'a, [u8]> + Sync,
{
    let big = run.len() > SMALL_RUN;
    let ties = run
        .chunk_by_mut(|a, b| a.0 == b.0)
        .filter(|g| g.len() > 1 && next_step(g[0].0, specs, si, depth).0 < specs.len());
    let each = |g: &mut [Entry]| {
        let (si, depth) = next_step(g[0].0, specs, si, depth);
        sort_run(g, specs, si, depth, cell);
    };
    if big {
        ties.collect::<Vec<_>>().into_par_iter().for_each(each);
    } else {
        ties.for_each(each);
    }
}

/// 앞선 기준·구간이 모두 같은 `run`(행번호 오름차순)을 `specs[si]`의
/// `depth`바이트 뒤부터 정렬한다.
fn sort_run<'a, C>(
    run: &mut [Entry],
    specs: &[SortSpec],
    mut si: usize,
    mut depth: usize,
    cell: &C,
) where
    C: Fn(u32, usize) -> Cow<'a, [u8]> + Sync,
{
    while let Some(&spec) = specs.get(si) {
        if spec.kind == SortKind::Text && run.len() <= SMALL_RUN {
            return sort_small_text_run(run, specs, si, depth, cell);
        }
        if spec.kind == SortKind::Text {
            // 같은 값이 반복되는 컬럼·긴 공통 접두사를 8바이트씩 나아가며 매번
            // 다시 읽지 않도록 한 번에 건너뛴다.
            match common_prefix(run, spec, depth, cell) {
                Some(d) => depth = d,
                None => {
                    (si, depth) = (si + 1, 0);
                    continue;
                }
            }
        }
        let rekey = |e: &mut Entry| e.0 = key_at(&cell(e.1, spec.col), spec, depth);
        if run.len() > SMALL_RUN {
            run.par_iter_mut().with_min_len(1024).for_each(rekey);
        } else {
            run.iter_mut().for_each(rekey);
        }
        let key = run[0].0;
        if run.iter().any(|e| e.0 != key) {
            if run.len() > SMALL_RUN {
                run.par_sort_unstable();
            } else {
                run.sort_unstable();
            }
            return sort_ties(run, specs, si, depth, cell);
        }
        // 전부 같으면 재귀 없이 다음 구간·기준으로.
        (si, depth) = next_step(key, specs, si, depth);
    }
}

/// `run`의 모든 값이 공유하는 접두사의 길이(`depth`까지는 이미 같다).
/// 값이 전부 똑같으면 `None`.
fn common_prefix<'a, C>(run: &[Entry], spec: SortSpec, depth: usize, cell: &C) -> Option<usize>
where
    C: Fn(u32, usize) -> Cow<'a, [u8]> + Sync,
{
    let first = cell(run[0].1, spec.col);
    let (len, same) = run
        .par_iter()
        .with_min_len(1024)
        .map(|e| {
            let v = cell(e.1, spec.col);
            if v == first {
                return (first.len(), true);
            }
            let from = depth.min(v.len()).min(first.len());
            let shared = v[from..]
                .iter()
                .zip(&first[from..])
                .take_while(|(a, b)| a == b || (spec.ci && a.eq_ignore_ascii_case(b)))
                .count();
            let len = from + shared;
            (len, len == v.len() && len == first.len())
        })
        .reduce(|| (usize::MAX, true), |a, b| (a.0.min(b.0), a.1 && b.1));
    (!same).then_some(len.max(depth))
}

/// 작은 묶음: 셀을 한 번씩만 꺼내 두고 남은 부분을 통째로 비교한다.
fn sort_small_text_run<'a, C>(
    run: &mut [Entry],
    specs: &[SortSpec],
    si: usize,
    depth: usize,
    cell: &C,
) where
    C: Fn(u32, usize) -> Cow<'a, [u8]> + Sync,
{
    let spec = specs[si];
    let mut cells: Vec<(Cow<'a, [u8]>, u32)> =
        run.iter().map(|e| (cell(e.1, spec.col), e.1)).collect();
    let cmp = |a: &[u8], b: &[u8]| {
        let (a, b) = (a.get(depth..).unwrap_or(b""), b.get(depth..).unwrap_or(b""));
        let ord = if spec.ci {
            let lower = u8::to_ascii_lowercase;
            a.iter().map(lower).cmp(b.iter().map(lower))
        } else {
            a.cmp(b)
        };
        if spec.dir == SortDir::Desc { ord.reverse() } else { ord }
    };
    cells.sort_unstable_by(|a, b| cmp(&a.0, &b.0).then(a.1.cmp(&b.1)));
    for (e, c) in run.iter_mut().zip(&cells) {
        e.1 = c.1;
    }
    if si + 1 == specs.len() {
        return;
    }
    let mut at = 0;
    for same in cells.chunk_by(|a, b| cmp(&a.0, &b.0).is_eq()) {
        if same.len() > 1 {
            sort_run(&mut run[at..at + same.len()], specs, si + 1, 0, cell);
        }
        at += same.len();
    }
}

/// `specs[si]`의 `depth` 구간 키가 `key`로 같은 행들이 다음에 볼 (기준, 위치).
/// 문자 키의 마지막 바이트가 0이면 값이 이 구간에서 끝난 것이라 다음 기준으로 간다.
fn next_step(key: Key, specs: &[SortSpec], si: usize, depth: usize) -> (usize, usize) {
    let spec = specs[si];
    let raw = if spec.dir == SortDir::Desc { !key } else { key };
    if spec.kind == SortKind::Text && raw & 0xFF != 0 {
        (si, depth + PREFIX_LEN)
    } else {
        (si + 1, 0)
    }
}

/// 셀 값 → 방향을 반영한 정수 키. 문자는 `depth`바이트부터 8바이트를 담는다.
/// 내림차순은 비트 반전이되, 비수치(`NUM_INVALID`)는 반전하지 않아 맨 뒤에 남는다.
fn key_at(value: &[u8], spec: SortSpec, depth: usize) -> Key {
    let raw = match spec.kind {
        SortKind::Text => text_key(value.get(depth..).unwrap_or(b""), spec.ci),
        SortKind::Number => match number_key(value) {
            NUM_INVALID => return NUM_INVALID,
            k => k,
        },
    };
    if spec.dir == SortDir::Desc { !raw } else { raw }
}

/// 셀 원문 바이트 → 화면 표시값 바이트(감싼 따옴표를 벗긴다). 따옴표를 남기면
/// 쉼표가 든 값만 `"`로 시작해 따로 묶이고, 숫자는 파싱되지 않는다.
fn display_bytes(raw: &[u8], enc: Encoding, delim: u8) -> Cow<'_, [u8]> {
    match raw {
        [b'"', inner @ .., b'"'] if memchr::memchr(b'"', inner).is_none() => Cow::Borrowed(inner),
        [b'"', ..] => {
            let text = parse::decode_line(raw, enc);
            let shown = crate::find::cell_display(&text, delim);
            Cow::Owned(crate::save::encode_bytes(&shown, enc))
        }
        _ => Cow::Borrowed(raw),
    }
}

/// 파일(mmap)에서 한 셀의 표시값 바이트를 꺼낸다. 없는 행·컬럼은 빈 값이다.
/// offsets 슬라이스를 직접 받아 RwLock을 잡지 않는다.
fn file_cell<'a>(
    bytes: &'a [u8],
    offsets: &[u64],
    total_bytes: u64,
    enc: Encoding,
    delim: u8,
    row: u32,
    col: usize,
) -> Cow<'a, [u8]> {
    let Some((s, e)) = LineIndex::range_in(offsets, total_bytes, row as usize) else {
        return Cow::Borrowed(b"");
    };
    let raw = &bytes[s as usize..e as usize];
    match enc {
        Encoding::Utf8 | Encoding::Cp949 => {
            match parse::field_slice(trim_newline(raw), delim, col) {
                Some(field) => display_bytes(field, enc, delim),
                None => Cow::Borrowed(b""),
            }
        }
        // field_slice는 단일 바이트 구분자 전용이라 디코딩해서 나눈다.
        Encoding::Utf16Le | Encoding::Utf16Be => {
            let text = parse::decode_line(raw, enc);
            let fields = parse::split_fields(text.trim_end_matches(['\r', '\n']), delim);
            Cow::Owned(fields.into_iter().nth(col).unwrap_or_default().into_bytes())
        }
    }
}

/// 편집 버퍼에서 한 셀의 표시값 바이트를 꺼낸다(`file_cell`의 인메모리 버전).
fn line_cell(lines: &[String], delim: u8, row: u32, col: usize) -> Cow<'_, [u8]> {
    match parse::field_slice(lines[row as usize].as_bytes(), delim, col) {
        Some(field) => display_bytes(field, Encoding::Utf8, delim),
        None => Cow::Borrowed(b""),
    }
}

/// 컬럼 하나로 정렬해 **데이터 행 번호의 permutation**을 반환한다. i번째 원소는
/// "정렬 순서 i번째로 보여줄 원본 데이터 행의 절대 논리 행번호"다.
/// 헤더 행(`data_start` 앞)은 포함되지 않는다. 순서·취소 규칙은 `sort_rows`.
#[allow(clippy::too_many_arguments)]
pub fn extract_and_sort(
    source: &Arc<Source>,
    index: &LineIndex,
    enc: Encoding,
    delim: u8,
    col: usize,
    data_start: usize,
    kind: SortKind,
    dir: SortDir,
    ci: bool,
    progress: Option<&(dyn Fn(usize) -> bool + Sync)>,
) -> Vec<u32> {
    let specs = [SortSpec { col, kind, dir, ci }];
    extract_and_multi_sort(source, index, enc, delim, &specs, data_start, progress)
}

/// 다중 컬럼 정렬. specs를 앞에서부터(1차→N차) 우선순위로 적용한다.
/// specs가 비었으면 빈 permutation.
pub fn extract_and_multi_sort(
    source: &Arc<Source>,
    index: &LineIndex,
    enc: Encoding,
    delim: u8,
    specs: &[SortSpec],
    data_start: usize,
    progress: Option<&(dyn Fn(usize) -> bool + Sync)>,
) -> Vec<u32> {
    let (offsets, total_bytes) = index.snapshot();
    let offsets: &[u64] = &offsets;
    let bytes = source.as_bytes();
    sort_rows(
        index.line_count().min(offsets.len()).saturating_sub(data_start),
        |i| (data_start + i) as u32,
        specs,
        |row, col| file_cell(bytes, offsets, total_bytes, enc, delim, row, col),
        progress,
    )
}

/// `extract_and_multi_sort`의 부분집합 버전. `rows`(논리 행번호 목록)만
/// 정렬한다 — 컬럼 필터가 걸린 뒤 "그 결과 안에서만 정렬"할 때 쓴다.
pub fn extract_and_multi_sort_subset(
    source: &Arc<Source>,
    index: &LineIndex,
    enc: Encoding,
    delim: u8,
    specs: &[SortSpec],
    rows: &[u32],
    progress: Option<&(dyn Fn(usize) -> bool + Sync)>,
) -> Vec<u32> {
    let (offsets, total_bytes) = index.snapshot();
    let offsets: &[u64] = &offsets;
    let bytes = source.as_bytes();
    sort_rows(
        rows.len(),
        |i| rows[i],
        specs,
        |row, col| file_cell(bytes, offsets, total_bytes, enc, delim, row, col),
        progress,
    )
}

/// 편집 버퍼를 정렬해 데이터 행(data_start..)의 permutation을 반환한다.
/// 순서는 파일 경로(`extract_and_multi_sort`)와 같다.
pub fn sort_lines(lines: &[String], specs: &[SortSpec], delim: u8, data_start: usize) -> Vec<u32> {
    sort_rows(
        lines.len().saturating_sub(data_start),
        |i| (data_start + i) as u32,
        specs,
        |row, col| line_cell(lines, delim, row, col),
        None,
    )
}

/// `sort_lines`의 부분집합 버전. `rows`(논리 행번호 목록)만 정렬한다 — 편집
/// 모드에서 필터가 걸린 동안 **화면 표시 순서만** 바꿀 때 쓴다.
pub fn sort_lines_subset(lines: &[String], specs: &[SortSpec], delim: u8, rows: &[u32]) -> Vec<u32> {
    sort_rows(rows.len(), |i| rows[i], specs, |row, col| line_cell(lines, delim, row, col), None)
}

/// 뒤쪽 CR/LF만 제거한 슬라이스.
fn trim_newline(b: &[u8]) -> &[u8] {
    let mut end = b.len();
    while end > 0 && (b[end - 1] == b'\n' || b[end - 1] == b'\r') {
        end -= 1;
    }
    &b[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source;
    use std::io::Write;

    fn temp(content: &[u8]) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut p = std::env::temp_dir();
        p.push(format!("tv_sort_{}_{}.csv", std::process::id(), id));
        std::fs::File::create(&p).unwrap().write_all(content).unwrap();
        p
    }

    /// 파일을 열어 인덱싱 완료까지 기다린 (Source, LineIndex)를 만든다.
    fn open_indexed(content: &[u8]) -> (Arc<Source>, LineIndex) {
        let p = temp(content);
        let src = Arc::new(source::open(&p).unwrap());
        let idx = LineIndex::new(src.len());
        let ctx = egui::Context::default();
        let h = crate::indexer::spawn_indexer(src.clone(), idx.clone(), Encoding::Utf8, ctx);
        h.join().unwrap();
        (src, idx)
    }

    #[test]
    fn progress_returning_false_cancels_sort() {
        let p = temp(b"3\n1\n2\n");
        let src = Arc::new(source::open(&p).unwrap());
        let idx = LineIndex::new(src.len());
        crate::indexer::spawn_indexer(src.clone(), idx.clone(), Encoding::Utf8, egui::Context::default())
            .join()
            .unwrap();
        let stop = |_: usize| false;
        let perm = extract_and_sort(&src, &idx, Encoding::Utf8, b',', 0, 0, SortKind::Number, SortDir::Asc, false, Some(&stop));
        assert!(perm.is_empty(), "취소된 정렬은 빈 permutation");
        let specs = [SortSpec { col: 0, kind: SortKind::Number, dir: SortDir::Asc, ci: false }];
        assert!(extract_and_multi_sort(&src, &idx, Encoding::Utf8, b',', &specs, 0, Some(&stop)).is_empty());
        assert!(extract_and_multi_sort_subset(&src, &idx, Encoding::Utf8, b',', &specs, &[0, 1, 2], Some(&stop)).is_empty());
    }

    #[test]
    fn text_sort_ascending() {
        // 컬럼 0을 문자 오름차순: banana, apple, cherry → apple, banana, cherry
        // 원본 행번호: 0 banana, 1 apple, 2 cherry → permutation [1,0,2]
        let (src, idx) = open_indexed(b"banana\napple\ncherry\n");
        let perm = extract_and_sort(&src, &idx, Encoding::Utf8, b',', 0, 0, SortKind::Text, SortDir::Asc, false, None);
        assert_eq!(perm, vec![1, 0, 2]);
    }

    #[test]
    fn text_sort_descending() {
        let (src, idx) = open_indexed(b"banana\napple\ncherry\n");
        let perm = extract_and_sort(&src, &idx, Encoding::Utf8, b',', 0, 0, SortKind::Text, SortDir::Desc, false, None);
        // cherry, banana, apple → 원본 [2,0,1]
        assert_eq!(perm, vec![2, 0, 1]);
    }

    #[test]
    fn number_sort_beats_lexicographic() {
        // 문자면 "10" < "2" < "9" 지만, 숫자면 2 < 9 < 10 이어야 한다.
        // 원본: 0 "10", 1 "2", 2 "9" → 숫자 오름 permutation [1,2,0]
        let (src, idx) = open_indexed(b"10\n2\n9\n");
        let perm = extract_and_sort(&src, &idx, Encoding::Utf8, b',', 0, 0, SortKind::Number, SortDir::Asc, false, None);
        assert_eq!(perm, vec![1, 2, 0]);
    }

    #[test]
    fn number_sort_descending() {
        let (src, idx) = open_indexed(b"10\n2\n9\n");
        let perm = extract_and_sort(&src, &idx, Encoding::Utf8, b',', 0, 0, SortKind::Number, SortDir::Desc, false, None);
        // 10, 9, 2 → 원본 [0,2,1]
        assert_eq!(perm, vec![0, 2, 1]);
    }

    #[test]
    fn non_numeric_goes_last_ascending() {
        // 숫자 정렬에서 비수치("abc")는 맨 뒤. 원본: 0 "5", 1 "abc", 2 "1"
        // 오름: 1, 5, [abc] → [2,0,1]
        let (src, idx) = open_indexed(b"5\nabc\n1\n");
        let perm = extract_and_sort(&src, &idx, Encoding::Utf8, b',', 0, 0, SortKind::Number, SortDir::Asc, false, None);
        assert_eq!(perm, vec![2, 0, 1]);
    }

    #[test]
    fn non_numeric_goes_last_descending_too() {
        // 내림차순에서도 비수치는 맨 뒤(방향 무관하게 뒤).
        let (src, idx) = open_indexed(b"5\nabc\n1\n");
        let perm = extract_and_sort(&src, &idx, Encoding::Utf8, b',', 0, 0, SortKind::Number, SortDir::Desc, false, None);
        // 내림: 5, 1, [abc] → [0,2,1]
        assert_eq!(perm, vec![0, 2, 1]);
    }

    #[test]
    fn stable_on_equal_keys() {
        // 같은 키(둘 다 "x")면 원본 행번호 순서 유지(tie-break).
        // 원본: 0 "x", 1 "a", 2 "x" → 문자 오름: a(1), x(0), x(2) → [1,0,2]
        let (src, idx) = open_indexed(b"x\na\nx\n");
        let perm = extract_and_sort(&src, &idx, Encoding::Utf8, b',', 0, 0, SortKind::Text, SortDir::Asc, false, None);
        assert_eq!(perm, vec![1, 0, 2]);
    }

    #[test]
    fn sorts_second_column() {
        // 2번째 컬럼(col=1) 숫자 오름. name,age 형태.
        // 원본(헤더 제외 가정 data_start=0): 0 "a,30", 1 "b,10", 2 "c,20"
        // age 오름: 10(1),20(2),30(0) → [1,2,0]
        let (src, idx) = open_indexed(b"a,30\nb,10\nc,20\n");
        let perm = extract_and_sort(&src, &idx, Encoding::Utf8, b',', 1, 0, SortKind::Number, SortDir::Asc, false, None);
        assert_eq!(perm, vec![1, 2, 0]);
    }

    #[test]
    fn header_row_excluded() {
        // has_header면 data_start=1. 헤더(0행)는 permutation에서 제외.
        // 원본: 0 "name"(헤더), 1 "banana", 2 "apple"
        // 문자 오름(데이터만): apple(2), banana(1) → [2,1]
        let (src, idx) = open_indexed(b"name\nbanana\napple\n");
        let perm = extract_and_sort(&src, &idx, Encoding::Utf8, b',', 0, 1, SortKind::Text, SortDir::Asc, false, None);
        assert_eq!(perm, vec![2, 1]);
    }

    #[test]
    fn missing_column_treated_as_empty_or_none() {
        // col=1을 요구하지만 어떤 행은 컬럼이 1개뿐. 숫자 정렬에서 그 행은 뒤로.
        // 원본: 0 "5,3", 1 "9"(col1 없음), 2 "5,1"
        // col1 숫자 오름: 1(row2), 3(row0), [none](row1) → [2,0,1]
        let (src, idx) = open_indexed(b"5,3\n9\n5,1\n");
        let perm = extract_and_sort(&src, &idx, Encoding::Utf8, b',', 1, 0, SortKind::Number, SortDir::Asc, false, None);
        assert_eq!(perm, vec![2, 0, 1]);
    }

    #[test]
    fn text_tie_break_beyond_prefix() {
        // 앞 16바이트가 완전히 동일하고 17번째에서 갈리는 두 문자열.
        // 인라인 prefix(16B)만 보면 키가 같아 tie-break가 원본 전체를 비교해야
        // 정확한 순서가 나온다. prefix = "abcdefghijklmnop"(16자).
        // row0 = ...mnop_Z, row1 = ...mnop_A, row2 = ...mnop_M
        // 문자 오름: _A(1), _M(2), _Z(0) → [1,2,0]
        let (src, idx) = open_indexed(
            b"abcdefghijklmnop_Z\nabcdefghijklmnop_A\nabcdefghijklmnop_M\n",
        );
        let perm = extract_and_sort(&src, &idx, Encoding::Utf8, b',', 0, 0, SortKind::Text, SortDir::Asc, false, None);
        assert_eq!(perm, vec![1, 2, 0], "17번째 바이트 차이로 tie-break되어야 함");
    }

    #[test]
    fn text_sort_shorter_prefix_first() {
        // 사전순: "ab" < "abc" < "b". prefix pack + 0패딩이 이 순서를 내는지.
        let (src, idx) = open_indexed(b"b\nabc\nab\n");
        let perm = extract_and_sort(&src, &idx, Encoding::Utf8, b',', 0, 0, SortKind::Text, SortDir::Asc, false, None);
        // ab(2), abc(1), b(0) → [2,1,0]
        assert_eq!(perm, vec![2, 1, 0]);
    }

    /// 실파일 정렬 성능 벤치. 환경변수 TV_BENCH_FILE로 tsv/csv 경로를 지정하면
    /// 맨 우측 컬럼 기준으로 숫자/문자 정렬 시간을 잰다(구분자는 확장자로 추정).
    ///   TV_BENCH_FILE=... cargo test --release bench_sort -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_sort() {
        use std::time::Instant;
        let path = match std::env::var("TV_BENCH_FILE") {
            Ok(p) => p,
            Err(_) => {
                eprintln!("TV_BENCH_FILE 미지정 — 스킵");
                return;
            }
        };
        let path = std::path::PathBuf::from(path);
        let delim = match path.extension().and_then(|e| e.to_str()) {
            Some("tsv") | Some("tab") => b'\t',
            _ => b',',
        };

        // 인덱싱(개행 스캔).
        let src = Arc::new(source::open(&path).unwrap());
        let idx = LineIndex::new(src.len());
        let ctx = egui::Context::default();
        let t_idx = Instant::now();
        crate::indexer::spawn_indexer(src.clone(), idx.clone(), Encoding::Utf8, ctx)
            .join()
            .unwrap();
        let idx_ms = t_idx.elapsed().as_secs_f64() * 1000.0;
        let rows = idx.line_count();
        let gb = src.len() as f64 / 1e9;

        // 맨 우측 컬럼 인덱스 = 첫 줄 필드 수 - 1.
        let first = {
            let (s, e) = idx.line_range(0).unwrap();
            let line = trim_newline(src.slice(s, e));
            let mut n = 1usize;
            for &b in line {
                if b == delim {
                    n += 1;
                }
            }
            n - 1
        };
        eprintln!(
            "file={} size={gb:.2}GB rows={rows} 맨우측col={first} (인덱싱 {idx_ms:.0}ms)",
            path.display()
        );

        // 숫자 정렬(맨 우측).
        let t = Instant::now();
        let perm = extract_and_sort(&src, &idx, Encoding::Utf8, delim, first, 0, SortKind::Number, SortDir::Asc, false, None);
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "숫자 정렬: {ms:8.1} ms  ({:.1} M rows/s)  perm_len={}",
            rows as f64 / 1e6 / (ms / 1000.0),
            perm.len()
        );

        // 문자 정렬(맨 우측).
        let t = Instant::now();
        let perm2 = extract_and_sort(&src, &idx, Encoding::Utf8, delim, first, 0, SortKind::Text, SortDir::Asc, false, None);
        let ms2 = t.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "문자 정렬: {ms2:8.1} ms  ({:.1} M rows/s)  perm_len={}",
            rows as f64 / 1e6 / (ms2 / 1000.0),
            perm2.len()
        );
    }

    #[test]
    fn number_sort_negatives_and_decimals() {
        // 음수/소수 섞인 숫자 정렬(정렬가능 u64 변환 검증).
        // 원본: 0 "-3.5", 1 "2", 2 "-10", 3 "0.5"
        // 오름: -10(2), -3.5(0), 0.5(3), 2(1) → [2,0,3,1]
        let (src, idx) = open_indexed(b"-3.5\n2\n-10\n0.5\n");
        let perm = extract_and_sort(&src, &idx, Encoding::Utf8, b',', 0, 0, SortKind::Number, SortDir::Asc, false, None);
        assert_eq!(perm, vec![2, 0, 3, 1]);
    }

    // ---- field_slice 인용 처리 수정에 대한 회귀 테스트 ----
    //
    // `parse::field_slice`는 예전에 모든 `"`(필드 중간에 나온 것 포함)를
    // in_quotes 토글로 취급해, `5" pipe`처럼 필드 중간에 리터럴 `"`가 있으면
    // 그 뒤 구분자를 인용 안으로 착각해 다음 필드까지 삼켜버렸다. 그 결과
    // `sort.rs`가 뽑는 정렬 키도 어긋났다(잘못 병합된 필드 → 숫자 파싱 실패 →
    // NUM_INVALID로 맨 뒤). 수정 후에는 "필드 첫 바이트가 `\"`일 때만 인용
    // 시작"이므로 중간의 `"`는 리터럴로 남고 구분자가 정상적으로 필드를 가른다.
    // 이 섹션은 그 수정이 sort 경로에서 실제로 지켜지는지 고정한다 — `sort::`
    // 테스트를 되돌려도(예: field_slice가 다시 망가지면) 여기서 반드시 깨져야 한다.

    #[test]
    fn number_sort_column_after_unquoted_mid_field_quote() {
        // 컬럼 0(문자, 인용 없음)에 리터럴 `"`가 중간에 낀 세 행. 컬럼 1(숫자)
        // 기준으로 오름차순 정렬한다.
        //   row0: `5" pipe,10,X`   → col1 = "10"
        //   row1: `size 6",100,ok` → col1 = "100"
        //   row2: `A"B,3,C`        → col1 = "3"
        //
        // 수정 전 field_slice는 col0의 `"`에서 in_quotes를 켠 채 그 뒤 첫 콤마를
        // "인용 안"으로 오인해 삼켰다 → col1을 요청해도 실제로는 col0 전체(콤마
        // 포함 뒷부분까지 병합된 것)나 잘못된 컬럼을 가리켜, 숫자 파싱이 실패하고
        // NUM_INVALID(맨 뒤)가 되는 행이 생겼다. 수정 후에는 세 행 모두 col1이
        // 정확히 "10"/"100"/"3"으로 뽑힌다.
        //
        // 기대 순서: 숫자 오름차순 3 < 10 < 100 → row2, row0, row1 → [2, 0, 1].
        let (src, idx) =
            open_indexed(b"5\" pipe,10,X\nsize 6\",100,ok\nA\"B,3,C\n");
        let perm = extract_and_sort(
            &src,
            &idx,
            Encoding::Utf8,
            b',',
            1,
            0,
            SortKind::Number,
            SortDir::Asc,
            false,
            None,
        );
        assert_eq!(
            perm,
            vec![2, 0, 1],
            "필드 중간의 리터럴 \" 때문에 컬럼1 숫자 키가 어긋나면 안 된다"
        );
    }

    #[test]
    fn quoted_field_with_embedded_delimiter_keeps_column_boundaries() {
        // 정상적으로 인용된 필드(`"a,b"`)는 내부 콤마가 구분자가 아니라 필드의
        // 일부다. 따라서 컬럼 0은 `"a,b"` 전체, 컬럼 1은 그 다음 값이어야 한다.
        // 이 케이스는 인용 로직 자체(필드 첫 바이트에서만 인용 시작)가 여전히
        // 살아 있는지 확인한다 — 위 테스트가 "중간 따옴표는 무시"만 보장하고
        // "진짜 인용"까지 망가뜨리지 않았는지 함께 고정한다.
        //
        // 컬럼 1 값 하나만 있는 두 행으로 오름 정렬해 col1이 실제로 "2"/"5"임을
        // (즉 "b"로 오분류되지 않았음을) permutation으로 확인한다.
        //   row0: `"a,b",2` → col1 = "2"
        //   row1: `"c,d",5` → col1 = "5"
        // 숫자 오름: 2 < 5 → row0, row1 → [0, 1].
        let (src, idx) = open_indexed(b"\"a,b\",2\n\"c,d\",5\n");
        let perm = extract_and_sort(
            &src,
            &idx,
            Encoding::Utf8,
            b',',
            1,
            0,
            SortKind::Number,
            SortDir::Asc,
            false,
            None,
        );
        assert_eq!(
            perm,
            vec![0, 1],
            "인용된 필드 내부 콤마가 구분자로 오인되면 컬럼1이 \"b\"/\"d\"가 되어 숫자 파싱이 실패한다"
        );
    }

    // ---- 다중 컬럼 정렬 ----

    fn spec(col: usize, kind: SortKind, dir: SortDir) -> SortSpec {
        // 기존 다중 테스트는 대소문자 구분(ci=false)을 가정하고 짜였으므로 기본 false.
        SortSpec { col, kind, dir, ci: false }
    }

    fn spec_ci(col: usize, kind: SortKind, dir: SortDir, ci: bool) -> SortSpec {
        SortSpec { col, kind, dir, ci }
    }

    #[test]
    fn multi_city_then_age() {
        // city(col0 문자 오름), age(col1 숫자 오름).
        // 원본: 0 "B,30", 1 "A,20", 2 "B,10", 3 "A,40"
        // 1차 city: A(1,3), B(0,2). 2차 age 오름 → A: 20(1),40(3); B: 10(2),30(0)
        // → [1,3,2,0]
        let (src, idx) = open_indexed(b"B,30\nA,20\nB,10\nA,40\n");
        let specs = [
            spec(0, SortKind::Text, SortDir::Asc),
            spec(1, SortKind::Number, SortDir::Asc),
        ];
        let perm = extract_and_multi_sort(&src, &idx, Encoding::Utf8, b',', &specs, 0, None);
        assert_eq!(perm, vec![1, 3, 2, 0]);
    }

    #[test]
    fn multi_mixed_direction() {
        // 1차 city 오름, 2차 age 내림.
        // 원본: 0 "B,30", 1 "A,20", 2 "B,10", 3 "A,40"
        // city: A(1,3), B(0,2). age 내림 → A: 40(3),20(1); B: 30(0),10(2)
        // → [3,1,0,2]
        let (src, idx) = open_indexed(b"B,30\nA,20\nB,10\nA,40\n");
        let specs = [
            spec(0, SortKind::Text, SortDir::Asc),
            spec(1, SortKind::Number, SortDir::Desc),
        ];
        let perm = extract_and_multi_sort(&src, &idx, Encoding::Utf8, b',', &specs, 0, None);
        assert_eq!(perm, vec![3, 1, 0, 2]);
    }

    #[test]
    fn multi_first_key_tie_breaks_to_second() {
        // 1차가 모두 같으면 2차로 완전히 갈린다.
        // 원본: 0 "x,3", 1 "x,1", 2 "x,2" → 1차 x 동률, 2차 숫자 오름 1(1),2(2),3(0)
        // → [1,2,0]
        let (src, idx) = open_indexed(b"x,3\nx,1\nx,2\n");
        let specs = [
            spec(0, SortKind::Text, SortDir::Asc),
            spec(1, SortKind::Number, SortDir::Asc),
        ];
        let perm = extract_and_multi_sort(&src, &idx, Encoding::Utf8, b',', &specs, 0, None);
        assert_eq!(perm, vec![1, 2, 0]);
    }

    #[test]
    fn multi_non_numeric_last_in_key() {
        // 2차 숫자 기준에서 비수치는 그 그룹 내 맨 뒤(오름/내림 무관).
        // 원본: 0 "A,5", 1 "A,abc", 2 "A,1"
        // 1차 A 동률, 2차 숫자 오름: 1(2),5(0),[abc](1) → [2,0,1]
        let (src, idx) = open_indexed(b"A,5\nA,abc\nA,1\n");
        let specs = [
            spec(0, SortKind::Text, SortDir::Asc),
            spec(1, SortKind::Number, SortDir::Asc),
        ];
        let perm = extract_and_multi_sort(&src, &idx, Encoding::Utf8, b',', &specs, 0, None);
        assert_eq!(perm, vec![2, 0, 1]);
    }

    #[test]
    fn multi_non_numeric_last_even_descending() {
        // 2차 숫자 내림에서도 비수치는 맨 뒤.
        // 원본: 0 "A,5", 1 "A,abc", 2 "A,1"
        // 2차 내림: 5(0),1(2),[abc](1) → [0,2,1]
        let (src, idx) = open_indexed(b"A,5\nA,abc\nA,1\n");
        let specs = [
            spec(0, SortKind::Text, SortDir::Asc),
            spec(1, SortKind::Number, SortDir::Desc),
        ];
        let perm = extract_and_multi_sort(&src, &idx, Encoding::Utf8, b',', &specs, 0, None);
        assert_eq!(perm, vec![0, 2, 1]);
    }

    // ---- 부분집합 정렬(필터+정렬 조합용) ----

    #[test]
    fn subset_sort_only_orders_given_rows() {
        // 원본: 0 "c", 1 "a", 2 "b", 3 "d". rows=[0,2,1] (3은 필터에서 빠짐)
        // 문자 오름으로 정렬하면 a(1), b(2), c(0) → [1,2,0]. 3은 후보에도
        // 없으니 결과에 나오면 안 된다.
        let (src, idx) = open_indexed(b"c\na\nb\nd\n");
        let specs = [spec(0, SortKind::Text, SortDir::Asc)];
        let rows = [0u32, 2, 1];
        let perm = extract_and_multi_sort_subset(&src, &idx, Encoding::Utf8, b',', &specs, &rows, None);
        assert_eq!(perm, vec![1, 2, 0]);
    }

    #[test]
    fn subset_sort_empty_rows_returns_empty() {
        let (src, idx) = open_indexed(b"a\nb\n");
        let specs = [spec(0, SortKind::Text, SortDir::Asc)];
        let perm = extract_and_multi_sort_subset(&src, &idx, Encoding::Utf8, b',', &specs, &[], None);
        assert!(perm.is_empty());
    }

    #[test]
    fn subset_sort_matches_full_sort_when_rows_cover_everything() {
        // rows가 파일 전체(데이터 행 전부)를 담으면 결과가 전체 정렬과 같아야
        // 한다(회귀 — 부분집합 경로가 전체 경로와 같은 키 인코딩을 쓰는지).
        let content = b"B,30\nA,20\nB,10\nA,40\n";
        let (src, idx) = open_indexed(content);
        let specs = [
            spec(0, SortKind::Text, SortDir::Asc),
            spec(1, SortKind::Number, SortDir::Asc),
        ];
        let full = extract_and_multi_sort(&src, &idx, Encoding::Utf8, b',', &specs, 0, None);
        let all_rows: Vec<u32> = (0..4).collect();
        let subset =
            extract_and_multi_sort_subset(&src, &idx, Encoding::Utf8, b',', &specs, &all_rows, None);
        assert_eq!(full, subset);
    }

    #[test]
    fn multi_single_spec_matches_single_sort() {
        // 기준 1개면 단일 정렬과 동일 결과(회귀).
        let (src, idx) = open_indexed(b"10\n2\n9\n");
        let single =
            extract_and_sort(&src, &idx, Encoding::Utf8, b',', 0, 0, SortKind::Number, SortDir::Asc, false, None);
        let multi = extract_and_multi_sort(
            &src,
            &idx,
            Encoding::Utf8,
            b',',
            &[spec(0, SortKind::Number, SortDir::Asc)],
            0,
            None,
        );
        assert_eq!(single, multi);
    }

    #[test]
    fn multi_empty_specs_returns_empty() {
        let (src, idx) = open_indexed(b"a\nb\n");
        let perm = extract_and_multi_sort(&src, &idx, Encoding::Utf8, b',', &[], 0, None);
        assert!(perm.is_empty());
    }

    // ---- case-insensitive ----

    #[test]
    fn single_text_case_sensitive_vs_insensitive() {
        // 원본: 0 "banana", 1 "Apple", 2 "cherry"
        // 대소문자 구분(ci=false, 바이트순): 'A'(0x41) < 'b'(0x62) < 'c'(0x63)
        //   → Apple(1), banana(0), cherry(2) = [1,0,2]
        // 대소문자 무시(ci=true, 소문자화): apple < banana < cherry
        //   → Apple(1), banana(0), cherry(2) = [1,0,2] (이 데이터는 동일)
        // 구분이 실제로 갈리는 케이스: "Zebra" vs "apple"
        //   구분: 'Z'(0x5A) < 'a'(0x61) → Zebra 먼저. 무시: apple < zebra → apple 먼저.
        let (src, idx) = open_indexed(b"Zebra\napple\n");
        let cs = extract_and_sort(&src, &idx, Encoding::Utf8, b',', 0, 0, SortKind::Text, SortDir::Asc, false, None);
        assert_eq!(cs, vec![0, 1], "구분: 대문자 Z가 소문자 a보다 앞");
        let ci = extract_and_sort(&src, &idx, Encoding::Utf8, b',', 0, 0, SortKind::Text, SortDir::Asc, true, None);
        assert_eq!(ci, vec![1, 0], "무시: apple이 zebra보다 앞");
    }

    #[test]
    fn ci_groups_mixed_case_together() {
        // 대소문자 무시면 "Apple"과 "apple"이 같은 그룹(동률) → 원본 순서 유지.
        // 원본: 0 "apple", 1 "Banana", 2 "Apple", 3 "banana"
        // 무시 오름: apple/Apple 그룹(0,2), banana/Banana 그룹(1,3)
        //   각 그룹 내 안정 정렬(원본 행번호) → [0,2,1,3]
        let (src, idx) = open_indexed(b"apple\nBanana\nApple\nbanana\n");
        let perm = extract_and_sort(&src, &idx, Encoding::Utf8, b',', 0, 0, SortKind::Text, SortDir::Asc, true, None);
        assert_eq!(perm, vec![0, 2, 1, 3]);
    }

    #[test]
    fn ci_tie_break_beyond_prefix() {
        // 앞 8바이트가 대소문자만 달라 ci 키는 같고, 9번째 이후에서 갈리는 경우
        // tie-break가 소문자화해 비교하는지. prefix "ABCDEFGH"(8자, ci 동률).
        // row0 = ABCDEFGH_z, row1 = abcdefgh_a → 무시: ..._a < ..._z → [1,0]
        let (src, idx) = open_indexed(b"ABCDEFGH_z\nabcdefgh_a\n");
        let perm = extract_and_sort(&src, &idx, Encoding::Utf8, b',', 0, 0, SortKind::Text, SortDir::Asc, true, None);
        assert_eq!(perm, vec![1, 0]);
    }

    #[test]
    fn multi_ci_spec() {
        // 다중에서 문자 기준 ci: "Zebra" vs "apple" 무시 → apple 먼저.
        let (src, idx) = open_indexed(b"Zebra\napple\n");
        let specs = [spec_ci(0, SortKind::Text, SortDir::Asc, true)];
        let perm = extract_and_multi_sort(&src, &idx, Encoding::Utf8, b',', &specs, 0, None);
        assert_eq!(perm, vec![1, 0]);
    }

    // ---- 값 전체 비교 ----

    /// 실제로 보고된 증상: 쉼표가 들어 따옴표로 감싼 주소는 `"경상` 뒤 1바이트에서
    /// 키가 끝나 경상남도와 경상북도가 섞였고, 따옴표 없는 주소와도 따로 묶였다.
    #[test]
    fn long_and_quoted_text_sorts_by_the_whole_value_on_every_path() {
        let rows = [
            "\"경상남도 창원시, 2\"",
            "\"경상북도 포항시, 1\"",
            "경상남도 창원시",
            "\"경상남도 김해시, 9\"",
            "경상북도 경주시",
            "",
            "\"경상남도 \"\"가\"\" 동, 1\"",
        ];
        let asc = [5u32, 6, 3, 2, 0, 4, 1];
        let text = rows.join("\n") + "\n";
        let lines: Vec<String> = rows.iter().map(|s| s.to_string()).collect();
        let all: Vec<u32> = (0..rows.len() as u32).collect();
        for (dir, want) in [
            (SortDir::Asc, asc.to_vec()),
            (SortDir::Desc, asc.iter().rev().copied().collect()),
        ] {
            let specs = [spec_ci(0, SortKind::Text, dir, true)];
            assert_eq!(sort_lines(&lines, &specs, b',', 0), want, "편집 {dir:?}");
            assert_eq!(sort_lines_subset(&lines, &specs, b',', &all), want, "편집+필터 {dir:?}");
            for enc in [Encoding::Utf8, Encoding::Cp949, Encoding::Utf16Le, Encoding::Utf16Be] {
                let src = Arc::new(Source::from_bytes(crate::save::encode_bytes(&text, enc)));
                let idx = LineIndex::new(src.len());
                crate::indexer::spawn_indexer(src.clone(), idx.clone(), enc, egui::Context::default())
                    .join()
                    .unwrap();
                let single =
                    extract_and_sort(&src, &idx, enc, b',', 0, 0, SortKind::Text, dir, true, None);
                assert_eq!(single, want, "단일 {enc:?} {dir:?}");
                let multi = extract_and_multi_sort(&src, &idx, enc, b',', &specs, 0, None);
                assert_eq!(multi, want, "다중 {enc:?} {dir:?}");
                let subset =
                    extract_and_multi_sort_subset(&src, &idx, enc, b',', &specs, &all, None);
                assert_eq!(subset, want, "필터 {enc:?} {dir:?}");
            }
        }
    }

    /// 첫 기준의 값이 8바이트 뒤에서 갈리면 둘째 기준을 보면 안 되고, 완전히
    /// 같을 때만 봐야 한다.
    #[test]
    fn second_spec_applies_only_when_the_whole_first_value_ties() {
        let lines: Vec<String> =
            ["부산광역시 나,1", "부산광역시 가,2", "부산광역시 나,0"].map(String::from).to_vec();
        let specs = [
            spec(0, SortKind::Text, SortDir::Asc),
            spec(1, SortKind::Number, SortDir::Asc),
        ];
        assert_eq!(sort_lines(&lines, &specs, b',', 0), [1, 2, 0]);
    }

    /// 따옴표로 감싼 숫자도 숫자다.
    #[test]
    fn quoted_numbers_sort_as_numbers() {
        let lines: Vec<String> = ["\"10\"", "9", "\"x\"", "\"2\""].map(String::from).to_vec();
        let specs = [spec(0, SortKind::Number, SortDir::Asc)];
        assert_eq!(sort_lines(&lines, &specs, b',', 0), [3, 1, 0, 2]);
    }

    /// 묶음 크기(작은/큰), 길이(8의 배수 안팎), 방향, 대소문자를 섞어 단순한
    /// 안정 정렬과 비교한다.
    #[test]
    fn sort_matches_a_naive_stable_sort() {
        let mut x = 12345u64;
        let mut rnd = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let words = ["", "a", "A", "12345678", "부산광역시 ", "\"", "서울, ", "12345678abcdefgh", "b"];
        let quote = |s: &str| {
            if s.contains(['"', ',']) { format!("\"{}\"", s.replace('"', "\"\"")) } else { s.to_owned() }
        };
        let mut values = Vec::new();
        let mut lines = Vec::new();
        for _ in 0..30_000 {
            let mut s = String::new();
            for _ in 0..rnd(5) {
                s.push_str(words[rnd(words.len() as u64) as usize]);
            }
            let n = rnd(4).to_string();
            lines.push(format!("{},{n},{}", quote(&s), quote(&s)));
            values.push([s.clone(), n, s]);
        }
        for dir in [SortDir::Asc, SortDir::Desc] {
            for ci in [false, true] {
                for specs in [
                    vec![spec_ci(0, SortKind::Text, dir, ci)],
                    vec![spec_ci(1, SortKind::Number, SortDir::Asc, false), spec_ci(0, SortKind::Text, dir, ci)],
                    vec![
                        spec_ci(0, SortKind::Text, SortDir::Asc, ci),
                        spec_ci(1, SortKind::Number, dir, false),
                        spec_ci(2, SortKind::Text, dir, false),
                    ],
                ] {
                    let mut want: Vec<u32> = (0..lines.len() as u32).collect();
                    want.sort_by(|&a, &b| {
                        specs.iter().fold(std::cmp::Ordering::Equal, |ord, s| {
                            ord.then_with(|| {
                                let (a, b) = (&values[a as usize][s.col], &values[b as usize][s.col]);
                                let ord = if s.ci {
                                    a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase())
                                } else {
                                    a.cmp(b)
                                };
                                if s.dir == SortDir::Desc { ord.reverse() } else { ord }
                            })
                        })
                    });
                    assert!(sort_lines(&lines, &specs, b',', 0) == want, "{specs:?}");
                }
            }
        }
    }

    /// 긴 공통 접두사가 있는 큰 묶음에서도 스택이 넘치지 않는다.
    #[test]
    fn long_common_prefix_does_not_overflow_the_stack() {
        let p = "가".repeat(20_000);
        let lines: Vec<String> = (0..SMALL_RUN + 10).map(|i| format!("{p}{}", i % 3)).collect();
        let order = sort_lines(&lines, &[spec(0, SortKind::Text, SortDir::Asc)], b',', 0);
        assert!(order.windows(2).all(|w| (w[0] % 3, w[0]) < (w[1] % 3, w[1])));
    }

    // ---- 인메모리 정렬(sort_lines) ----

    #[test]
    fn sort_lines_text_ascending() {
        let lines = vec![
            "banana".to_string(),
            "apple".to_string(),
            "cherry".to_string(),
        ];
        let specs = [spec(0, SortKind::Text, SortDir::Asc)];
        let order = sort_lines(&lines, &specs, b',', 0);
        assert_eq!(order, vec![1, 0, 2]);
    }

    #[test]
    fn sort_lines_multi_matches_mmap_path() {
        // 인메모리 정렬이 mmap 경로(extract_and_multi_sort)와 같은 결과.
        let content = b"B,30\nA,20\nB,10\nA,40\n";
        let (src, idx) = open_indexed(content);
        let specs = [
            spec(0, SortKind::Text, SortDir::Asc),
            spec(1, SortKind::Number, SortDir::Asc),
        ];
        let mmap_order = extract_and_multi_sort(&src, &idx, Encoding::Utf8, b',', &specs, 0, None);
        let lines: Vec<String> = "B,30\nA,20\nB,10\nA,40"
            .split('\n')
            .map(|s| s.to_string())
            .collect();
        let mem_order = sort_lines(&lines, &specs, b',', 0);
        assert_eq!(mmap_order, mem_order);
    }

    #[test]
    fn sort_lines_respects_data_start() {
        // data_start=1이면 헤더(0행) 제외, 데이터만 정렬한 논리 행번호 반환.
        let lines = vec![
            "name".to_string(),
            "banana".to_string(),
            "apple".to_string(),
        ];
        let specs = [spec(0, SortKind::Text, SortDir::Asc)];
        let order = sort_lines(&lines, &specs, b',', 1);
        // apple(2), banana(1) → [2,1]
        assert_eq!(order, vec![2, 1]);
    }

    #[test]
    fn sort_lines_subset_only_orders_given_rows() {
        // 원본: 0 "c", 1 "a", 2 "b", 3 "d". rows=[0,2,1] (3은 대상 밖).
        let lines = vec!["c".to_string(), "a".to_string(), "b".to_string(), "d".to_string()];
        let specs = [spec(0, SortKind::Text, SortDir::Asc)];
        let rows = [0u32, 2, 1];
        let order = sort_lines_subset(&lines, &specs, b',', &rows);
        assert_eq!(order, vec![1, 2, 0]);
    }

    #[test]
    fn sort_lines_subset_empty_rows_is_empty() {
        let lines = vec!["a".to_string()];
        let specs = [spec(0, SortKind::Text, SortDir::Asc)];
        assert!(sort_lines_subset(&lines, &specs, b',', &[]).is_empty());
    }
}
