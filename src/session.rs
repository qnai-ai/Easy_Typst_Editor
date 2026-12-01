//! 편집 세션: 열린 교재 하나의 조판 결과, 커서, 선택, 실행 취소, 저장.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value};
use typst::diag::{Severity, SourceDiagnostic};
use typst::model::Document;
use typst::syntax::FileId;
use typst::WorldExt;
use typst_kit::fonts::FontStore;
use typst_layout::PagedDocument;

use crate::edit::{self, Style, Work};
use crate::index::{Index, Reuse, G, K_ATOM, K_LOCK, K_MATH, K_NONE, K_STR, K_TEXT};
use crate::world::{Before, ProjectWorld};

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Pos { pub file: FileId, pub off: usize }

#[derive(Clone, Copy, Debug)]
struct Caret {
    pos: Pos,
    aff_end: bool,
    gi: Option<usize>,
    page: u32,
    x: f32,
    y: f32,
    size: f32,
}

struct ElemSel {
    file: FileId,
    range: std::ops::Range<usize>,
    name: String,
    /// 고를 때 누른 자리(쪽, x, y): 같은 요소가 여러 곳에 찍혔을 때 어느 것인지 가린다
    at: (u32, f32, f32),
    /// 이 요소의 상자(너비를 끌어 바꿀 수 있을 때)
    bx: Option<BoxSel>,
}

/// 지면의 상자 하나: 조판 결과의 프레임 묶음과, 그것을 만든 원고 자리(알 수 있을 때).
struct Bx {
    page: u32, x: f32, y: f32, w: f32, h: f32,
    depth: u32,
    /// 이 상자 안에 든 글리프의 색인 범위
    g0: usize, g1: usize,
    /// 채움·테두리를 그린 요소(block·box·rect …)의 원고 자리
    shape: Option<(FileId, std::ops::Range<usize>)>,
    /// 표·격자면 그 원고 자리
    grid: Option<(FileId, std::ops::Range<usize>)>,
    /// 표·격자의 칸마다 왼쪽 끝(지면 좌표)과 칸 사이 간격
    lefts: Vec<f32>,
    gutter: f32,
    /// 표·격자의 줄마다 위쪽 끝과 줄 사이 간격
    tops: Vec<f32>,
    rgutter: f32,
    /// 그림인지
    img: bool,
}

impl Bx {
    fn has(&self, x: f32, y: f32) -> bool { x >= self.x - 1.0 && x <= self.x + self.w + 1.0 && y >= self.y - 1.0 && y <= self.y + self.h + 1.0 }
    fn dist(&self, x: f32, y: f32) -> f32 {
        let dx = (self.x - x).max(x - self.x - self.w).max(0.0);
        let dy = (self.y - y).max(y - self.y - self.h).max(0.0);
        dx + dy
    }
    /// 칸마다의 너비. 칸 자리를 다 알지 못하면 빈 목록.
    fn col_widths(&self) -> Vec<f32> {
        let n = self.lefts.len();
        if n == 0 || self.lefts.iter().any(|l| l.is_nan()) { return vec![]; }
        (0..n).map(|i| if i + 1 < n { self.lefts[i + 1] - self.lefts[i] - self.gutter } else { self.x + self.w - self.lefts[i] }).collect()
    }
    /// 줄마다의 높이. 줄 자리를 다 알지 못하면 빈 목록.
    fn row_heights(&self) -> Vec<f32> {
        let n = self.tops.len();
        if n == 0 || self.tops.iter().any(|l| l.is_nan()) { return vec![]; }
        (0..n).map(|i| if i + 1 < n { self.tops[i + 1] - self.tops[i] - self.rgutter } else { self.y + self.h - self.tops[i] }).collect()
    }
}

/// 골라 둔 요소에 딸린 상자: 손잡이를 그릴 자리와 고칠 원고 자리.
struct BoxSel {
    file: FileId,
    range: std::ops::Range<usize>,
    name: String,
    grid: bool,
    page: u32, x: f32, y: f32, w: f32, h: f32,
    cols: Vec<f32>,
    /// 칸 사이 경계의 x(지면 좌표)
    bounds: Vec<f32>,
    /// 줄마다의 높이와, 줄 사이 경계의 y
    rows: Vec<f32>,
    rbounds: Vec<f32>,
    /// 같은 원고 자리에서 나온 상자의 수(템플릿 요소면 여러 곳)
    copies: usize,
    /// 이 곳만 따로 바꿀 수 있는지(템플릿 함수를 부른 자리를 안다)
    local: bool,
}

struct BoxWalk<'a> {
    world: &'a ProjectWorld,
    page: u32,
    g: usize,
    out: Vec<Bx>,
    /// 방금 지나온 표·격자 표식: 바로 다음 프레임 묶음이 그 표다
    pending: Option<((FileId, std::ops::Range<usize>), f32, f32)>,
}

impl BoxWalk<'_> {
    fn src(&self, span: typst::syntax::Span) -> Option<(FileId, std::ops::Range<usize>)> {
        let id = span.id()?;
        if !self.world.in_project(id) { return None; }
        Some((id, self.world.range(span)?))
    }

    fn frame(&mut self, frame: &typst::layout::Frame, ts: typst::layout::Transform, me: Option<usize>, grid: Option<usize>, depth: u32) {
        use typst::foundations::Value;
        use typst::introspection::Tag;
        use typst::layout::{FrameItem, Point, Transform};
        for (pos, item) in frame.items() {
            let pending = self.pending.take();
            match item {
                FrameItem::Group(group) => {
                    let ts2 = ts.pre_concat(Transform::translate(pos.x, pos.y)).pre_concat(group.transform);
                    let a = Point::zero().transform(ts2);
                    let b = Point::new(group.frame.width(), group.frame.height()).transform(ts2);
                    let (ax, ay, bx, by) = (a.x.to_pt() as f32, a.y.to_pt() as f32, b.x.to_pt() as f32, b.y.to_pt() as f32);
                    let idx = self.out.len();
                    self.out.push(Bx {
                        page: self.page, x: ax.min(bx), y: ay.min(by), w: (bx - ax).abs(), h: (by - ay).abs(), depth,
                        g0: self.g, g1: self.g, shape: None,
                        grid: pending.as_ref().map(|p| p.0.clone()), lefts: vec![], gutter: pending.as_ref().map(|p| p.1).unwrap_or(0.0),
                        tops: vec![], rgutter: pending.map(|p| p.2).unwrap_or(0.0), img: false,
                    });
                    let inner = if self.out[idx].grid.is_some() { Some(idx) } else { grid };
                    self.frame(&group.frame, ts2, Some(idx), inner, depth + 1);
                    self.out[idx].g1 = self.g;
                }
                FrameItem::Text(t) => self.g += t.glyphs.len(),
                // 그림: 제 크기가 곧 상자다
                FrameItem::Image(_, size, span) => {
                    let a = Point::new(pos.x, pos.y).transform(ts);
                    let b = Point::new(pos.x + size.x, pos.y + size.y).transform(ts);
                    let (ax, ay, bx, by) = (a.x.to_pt() as f32, a.y.to_pt() as f32, b.x.to_pt() as f32, b.y.to_pt() as f32);
                    self.out.push(Bx {
                        page: self.page, x: ax.min(bx), y: ay.min(by), w: (bx - ax).abs(), h: (by - ay).abs(), depth,
                        g0: self.g, g1: self.g, shape: self.src(*span), grid: None, lefts: vec![], gutter: 0.0,
                        tops: vec![], rgutter: 0.0, img: true,
                    });
                }
                // 상자의 바탕(채움·테두리): 상자와 너비가 같고 왼쪽 끝에서 시작하는 도형
                FrameItem::Shape(shape, span) => {
                    if let Some(i) = me {
                        if self.out[i].shape.is_none() {
                            let bb = shape.geometry.bbox(None);
                            let (x0, x1) = ((pos.x + bb.min.x).to_pt() as f32, (pos.x + bb.max.x).to_pt() as f32);
                            let (y0, y1) = ((pos.y + bb.min.y).to_pt() as f32, (pos.y + bb.max.y).to_pt() as f32);
                            let (fw, fh) = (frame.width().to_pt() as f32, frame.height().to_pt() as f32);
                            // 한쪽 변에만 그은 테두리(`stroke: (left: ..)`)는 그 변을 따라 선 선이다
                            let side = y0.abs() < 1.5 && (y1 - fh).abs() < 2.0
                                && ((x0.abs() < 1.5 && x1.abs() < 1.5) || ((x0 - fw).abs() < 1.5 && (x1 - fw).abs() < 1.5));
                            if (x0.abs() < 1.5 && (x1 - x0 - fw).abs() < 2.0) || side {
                                self.out[i].shape = self.src(*span);
                            }
                        }
                    }
                }
                FrameItem::Tag(Tag::Start(c, _)) => match c.func().name() {
                    "grid" | "table" => {
                        // 칸 사이 간격(첫 값만 본다)
                        let gut = |key: &str| match c.get_by_name(key) {
                            Ok(Value::Array(a)) => match a.iter().next() {
                                Some(Value::Length(l)) => l.abs.to_pt() as f32,
                                Some(Value::Relative(r)) => r.abs.abs.to_pt() as f32,
                                _ => 0.0,
                            },
                            _ => 0.0,
                        };
                        let (gutter, rgutter) = (gut("column-gutter"), gut("row-gutter"));
                        self.pending = self.src(c.span()).map(|s| (s, gutter, rgutter));
                    }
                    "cell" => {
                        let at = Point::new(pos.x, pos.y).transform(ts);
                        if let (Some(gi), Ok(Value::Int(x))) = (grid, c.get_by_name("x")) {
                            let px = at.x.to_pt() as f32;
                            let v = &mut self.out[gi].lefts;
                            let x = x.max(0) as usize;
                            if x < 64 {
                                if v.len() <= x { v.resize(x + 1, f32::NAN); }
                                if v[x].is_nan() || px < v[x] { v[x] = px; }
                            }
                        }
                        if let (Some(gi), Ok(Value::Int(y))) = (grid, c.get_by_name("y")) {
                            let py = at.y.to_pt() as f32;
                            let v = &mut self.out[gi].tops;
                            let y = y.max(0) as usize;
                            if y < 200 {
                                if v.len() <= y { v.resize(y + 1, f32::NAN); }
                                if v[y].is_nan() || py < v[y] { v[y] = py; }
                            }
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }
}

/// 고치고 있는 수식: 지면에서 누른 수식(또는 새로 넣는 수식)과, 고치기 전의 파일 본문.
struct MathSel {
    file: FileId,
    /// 원고에서 수식(`$..$`)의 구간. 아직 넣지 않은 새 수식이면 None.
    range: Option<std::ops::Range<usize>>,
    /// 고치기 시작하기 전의 파일 본문(Esc로 되돌릴 때)
    base: String,
    /// 이 수식을 고쳐 되돌리기 걸음을 하나 쌓았는지
    stepped: bool,
    /// 수식을 찾지 못할 때(새 수식) 상자를 그릴 자리: (쪽, x, 기준선 y, 글자 크기)
    spot: (u32, f32, f32, f32),
    caret_before: Option<Pos>,
    err: Option<String>,
}

struct Lock { page: u32, x: f32, y: f32, w: f32, h: f32, reason: String }

struct Step {
    file: FileId,
    before: String,
    after: String,
    caret_before: Option<Pos>,
    caret_after: Option<Pos>,
    /// 이어지는 같은 갈래의 걸음은 하나로 합친다: 0 = 따로, 1 = 글자 입력, 2 = 글자 지우기
    kind: u8,
    time: Instant,
}

/// 바로 앞 걸음과 한 묶음인 걸음(두 파일을 함께 고친 경우): 되돌릴 때 함께 되돌린다.
const LINKED: u8 = 9;

/// 찾기에서 줄이 바뀌는 자리(공백 없이 줄만 넘어간 곳)를 나타내는 표식.
const SOFT: char = '\u{1}';

struct Comp { file: FileId, base_text: String, base_caret: usize, base_anchor: usize, caret_before: Option<Pos> }

pub struct Problem { pub title: String, pub detail: String, pub hint: String }

pub struct Session {
    pub world: ProjectWorld,
    doc: PagedDocument,
    ix: Index,
    hashes: Vec<String>,
    pub main_path: PathBuf,
    pub title: String,
    caret: Option<Caret>,
    anchor: Option<Pos>,
    lock: Option<Lock>,
    elem: Option<ElemSel>,
    undo: Vec<Step>,
    redo: Vec<Step>,
    comp: Option<Comp>,
    goal_x: Option<f32>,
    msg: Option<(String, &'static str)>,
    pub warnings: Vec<Problem>,
    rev: u64,
    last_ms: u64,
    timing: String,
    ix_src: Vec<(FileId, String)>,
    under_fn: String,
    /// 커서(또는 상자가 없는 고른 요소)를 품은 가장 가까운 상자·표: 요소를 고르지 않아도 손잡이를 보여 준다
    cbox: Option<ElemSel>,
    math: Option<MathSel>,
}

fn editable(g: &G) -> bool { (g.kind == K_TEXT || g.kind == K_ATOM || g.kind == K_STR) && g.e > g.s }
fn charlevel(g: &G) -> bool { g.kind == K_TEXT || g.kind == K_STR }

pub fn translate(world: &ProjectWorld, d: &SourceDiagnostic) -> Problem {
    let m = d.message.to_string();
    let mut place = String::new();
    if let Some(id) = d.span.id() {
        if let (Some(src), Some(r)) = (world.source_of(id), world.range(d.span)) {
            if let Some(line) = src.lines().byte_to_line(r.start) {
                place = crate::lang::f("{0} {1}행", &[&id.vpath().get_without_slash(), &(line + 1)]);
            }
        }
    }
    let (title, hint) = if m.contains("file not found") {
        ("조판에 필요한 파일을 찾지 못했습니다.", "main.typ가 있는 폴더(또는 그 아래 폴더)에 이 파일이 있는지, 이름이 바뀌지 않았는지 확인해 주세요.")
    } else if m.contains("unknown font family") {
        ("문서에 쓰인 글꼴이 이 컴퓨터에 없습니다.", "글꼴을 설치한 뒤 문서를 다시 열어 주세요. 지금은 다른 글꼴로 대신 짜여 쪽 나눔이 달라질 수 있습니다.")
    } else if m.contains("access denied") || m.contains("project root") || m.contains("outside") {
        ("문서 폴더 밖의 파일을 불러오려 했습니다.", "main.typ가 문서 폴더의 맨 위에 있는지 확인해 주세요.")
    } else if m.contains("package") || m.contains("패키지") {
        ("문서가 쓰는 Typst 패키지가 이 컴퓨터에 없습니다.", "문서가 쓰는 공통 패키지를 이 컴퓨터의 typst에 이어 준 뒤(문서 폴더의 link.ps1 같은 설치 스크립트 실행, 또는 평소 방식으로 한 번 조판) 다시 열어 주세요.")
    } else if m.contains("failed to decode image") || m.contains("unknown image format") {
        ("그림 파일을 읽지 못했습니다.", "그림 파일이 깨지지 않았는지 확인해 주세요.")
    } else {
        ("원고에 조판 오류가 있습니다.", "원고(.typ)를 평소 쓰는 편집기에서 고친 뒤 다시 열어 주세요.")
    };
    let mut detail = m;
    if !place.is_empty() { detail = format!("{detail}  ({place})"); }
    for h in d.hints.iter() { detail.push_str(&format!("  · {}", h.v)); }
    Problem { title: title.into(), detail, hint: hint.into() }
}

impl Session {
    pub fn open(main: &Path, fonts: Arc<FontStore>) -> Result<Session, Vec<Problem>> {
        let main = main.canonicalize().unwrap_or(main.to_path_buf());
        let main = PathBuf::from(main.to_string_lossy().trim_start_matches(r"\\?\").to_string());
        if !main.is_file() {
            return Err(vec![Problem { title: "파일을 찾지 못했습니다.".into(), detail: main.display().to_string(), hint: "파일이 옮겨졌거나 지워졌는지 확인해 주세요.".into() }]);
        }
        let mut root = main.parent().unwrap().to_path_buf();
        let mut last_err = vec![];
        for _ in 0..3 {
            let world = match ProjectWorld::new(&root, &main, fonts.clone()) {
                Ok(w) => w,
                Err(e) => return Err(vec![Problem { title: e, detail: String::new(), hint: String::new() }]),
            };
            let res = typst::compile::<PagedDocument>(&world);
            match res.output {
                Ok(doc) => {
                    let warnings = res.warnings.iter().filter(|w| w.severity == Severity::Warning)
                        .map(|w| translate(&world, w)).collect::<Vec<_>>();
                    let ix = Index::build(&world, &doc, None);
                    let title = doc.info().title.as_ref().map(|t| t.to_string()).filter(|t| !t.is_empty())
                        .unwrap_or_else(|| root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default());
                    let mut s = Session {
                        world, doc, ix, hashes: vec![], main_path: main.clone(), title,
                        caret: None, anchor: None, lock: None, elem: None, undo: vec![], redo: vec![], comp: None,
                        goal_x: None, msg: None, warnings, rev: 0, last_ms: 0, timing: String::new(), ix_src: vec![], under_fn: String::new(), cbox: None, math: None,
                    };
                    s.hashes = Self::hash_pages(&s.doc);
                    s.under_fn = s.world.underline_fn();
                    if let Some(w) = s.warnings.first() {
                        s.msg = Some((format!("{} {}", w.title, w.detail), "warn"));
                    }
                    return Ok(s);
                }
                Err(errs) => {
                    let outside = errs.iter().any(|e| {
                        let m = e.message.as_str();
                        m.contains("access denied") || m.contains("project root") || m.contains("outside")
                    });
                    last_err = errs.iter().map(|e| translate(&world, e)).collect();
                    if outside {
                        if let Some(p) = root.parent() { root = p.to_path_buf(); continue; }
                    }
                    break;
                }
            }
        }
        Err(last_err)
    }

    /// 파일 본문을 바꾼다. 지금 색인이 어느 본문으로 만들어졌는지 기억해 둔다.
    fn set_text(&mut self, file: FileId, text: &str) {
        if !self.ix_src.iter().any(|(f, _)| *f == file) {
            if let Some(old) = self.world.text_of(file) { self.ix_src.push((file, old)); }
        }
        self.world.set_text(file, text);
    }

    fn hash_pages(doc: &PagedDocument) -> Vec<String> {
        doc.pages().iter().map(|p| {
            let h = typst::utils::hash128(&p.frame);
            format!("{:x}", (h as u64) ^ ((h >> 64) as u64))
        }).collect()
    }

    fn compile(&mut self) -> Result<(), String> {
        let t0 = Instant::now();
        let res = typst::compile::<PagedDocument>(&self.world);
        let t1 = t0.elapsed();
        match res.output {
            Ok(doc) => {
                let hashes = Self::hash_pages(&doc);
                // 고친 자리 뒤의 글자들은 원본 위치가 밀린다
                let mut shifts = vec![];
                for (file, old) in self.ix_src.drain(..) {
                    let Some(new) = self.world.text_of(file) else { continue };
                    if new == old { continue; }
                    let (ob, nb) = (old.as_bytes(), new.as_bytes());
                    let mut pre = 0;
                    while pre < ob.len() && pre < nb.len() && ob[pre] == nb[pre] { pre += 1; }
                    let mut suf = 0;
                    while suf < ob.len() - pre && suf < nb.len() - pre && ob[ob.len() - 1 - suf] == nb[nb.len() - 1 - suf] { suf += 1; }
                    shifts.push((file, (ob.len() - suf) as u32, nb.len() as i64 - ob.len() as i64));
                }
                let ix = Index::build(&self.world, &doc, Some(Reuse { old: &self.ix, old_hashes: &self.hashes, new_hashes: &hashes, shifts }));
                let t2 = t0.elapsed();
                self.ix = ix;
                self.doc = doc;
                self.hashes = hashes;
                self.rev += 1;
                if self.rev % 12 == 0 { typst::comemo::evict(30); }
                let t3 = t0.elapsed();
                self.timing = crate::lang::f("조판 {0}ms · 색인 {1}ms · 정리 {2}ms", &[&t1.as_millis(), &(t2 - t1).as_millis(), &(t3 - t2).as_millis()]);
                Ok(())
            }
            Err(errs) => Err(errs.first().map(|e| e.message.to_string()).unwrap_or_default()),
        }
    }

    pub fn is_dirty(&self) -> bool { !self.world.dirty_files().is_empty() }

    // ───────────── 위치 찾기

    fn glyph(&self, gi: usize) -> &G { &self.ix.glyphs[gi] }

    fn caret_on(&self, gi: usize, off: usize) -> Caret {
        let g = self.glyph(gi);
        let (s, e) = (g.s as usize, g.e as usize);
        let x = if off <= s { g.x0 } else if off >= e { g.x1 } else {
            g.x0 + (g.x1 - g.x0) * (off - s) as f32 / (e - s) as f32
        };
        Caret { pos: Pos { file: g.file.unwrap(), off }, aff_end: off >= e && e > s, gi: Some(gi), page: g.page, x, y: g.y, size: g.size }
    }

    fn locate(&self, pos: Pos, aff_end: bool, hint: Option<(u32, f32, f32)>) -> Caret {
        let none = Caret { pos, aff_end, gi: None, page: hint.map(|h| h.0).unwrap_or(0), x: hint.map(|h| h.1).unwrap_or(0.0), y: hint.map(|h| h.2).unwrap_or(0.0), size: 10.0 };
        let Some(v) = self.ix.by_file.get(&pos.file) else { return none };
        let off = pos.off as u32;
        let i0 = v.partition_point(|x| x.0 < off);
        let (mut a, mut b, mut c) = (vec![], vec![], vec![]);
        for &(s, gi) in &v[i0..] { if s != off { break; } if self.glyph(gi as usize).e > s { a.push(gi as usize); } }
        let mut j = i0;
        let mut steps = 0;
        while j > 0 && steps < 16 {
            j -= 1; steps += 1;
            let g = self.glyph(v[j].1 as usize);
            if g.e == off && g.e > g.s { b.push(v[j].1 as usize); } else if g.e > off { c.push(v[j].1 as usize); }
        }
        let score = |gi: &usize| {
            let g = self.glyph(*gi);
            match hint {
                Some((p, x, y)) => (g.page as f32 - p as f32).abs() * 100000.0 + (g.y - y).abs() * 3.0 + (g.x0 - x).abs() * 0.01,
                None => *gi as f32,
            }
        };
        let best = |v: &Vec<usize>| v.iter().copied().min_by(|x, y| score(x).partial_cmp(&score(y)).unwrap());
        let order: [&Vec<usize>; 3] = if aff_end { [&b, &a, &c] } else { [&a, &b, &c] };
        for set in order {
            if let Some(gi) = best(set) { return self.caret_on(gi, pos.off); }
        }
        // 글자가 없는 자리(탭 뒤, 빈 문단 등): 가장 가까운 앞 글자의 오른쪽
        if i0 > 0 {
            // 원고에서 바로 앞에 있는 글자(같은 글자가 여러 곳에 찍혔으면 그중 가까운 것)
            let s_last = v[i0 - 1].0;
            let from = v[..i0].partition_point(|x| x.0 < s_last);
            let cands: Vec<usize> = v[from..i0].iter().map(|x| x.1 as usize).collect();
            if let Some(gi) = best(&cands).or(cands.last().copied()) {
                let g = self.glyph(gi);
                let mut cr = self.caret_on(gi, g.e as usize);
                if let Some(t) = self.world.text_of(pos.file) { cr.x += edit::tabs_between(&t, g.e as usize, pos.off); }
                cr.pos = pos; cr.aff_end = true;
                return cr;
            }
        }
        if let Some(&(_, gi)) = v.get(i0) {
            let mut cr = self.caret_on(gi as usize, self.glyph(gi as usize).s as usize);
            cr.pos = pos;
            return cr;
        }
        none
    }

    fn hit(&self, page: usize, x: f32, y: f32) -> Option<(usize, bool)> {
        let &(a, b) = self.ix.page_ranges.get(page)?;
        let mut best: Option<(usize, f32)> = None;
        let mut best_e: Option<(usize, f32)> = None;
        for gi in a..b {
            let g = &self.ix.glyphs[gi];
            let (top, bot) = (g.y - g.size * 0.92, g.y + g.size * 0.36);
            let dy = if y < top { top - y } else if y > bot { y - bot } else { 0.0 };
            if dy > 30.0 { continue; }
            let dx = if x < g.x0 { g.x0 - x } else if x > g.x1 { x - g.x1 } else { 0.0 };
            let sc = dy * 6.0 + dx;
            if best.map_or(true, |b| sc < b.1) { best = Some((gi, sc)); }
            if editable(g) && best_e.map_or(true, |b| sc < b.1) { best_e = Some((gi, sc)); }
        }
        let (gi, sc) = best?;
        if sc == 0.0 { return Some((gi, true)); }
        // 수식은 글자 사이가 넓게 벌어진다(연산자 둘레, 분수·첨자): 그 틈을 눌러도 수식을 누른 것으로 본다
        let g = &self.ix.glyphs[gi];
        if g.kind == K_MATH && sc < g.size * 0.8 { return Some((gi, false)); }
        match best_e { Some((ge, _)) => Some((ge, false)), None => Some((gi, false)) }
    }

    fn char_bounds(&self, g: &G) -> Vec<usize> {
        let (s, e) = (g.s as usize, g.e as usize);
        let mut v = vec![s];
        if charlevel(g) {
            if let Some(t) = self.world.text_of(g.file.unwrap()) {
                if let Some(sl) = t.get(s..e) { for (o, _) in sl.char_indices().skip(1) { v.push(s + o); } }
            }
        }
        v.push(e);
        v
    }

    /// 커서가 글자 없는 빈 문단에 있으면(Enter 직후), 그 문단이 놓일 자리를 어림한다: (x, 기준선 y).
    /// 빈 문단은 조판 결과에 흔적이 없어서, 앞 문단의 마지막 줄 아래에 줄 간격만큼 내려 잡는다.
    fn empty_par_spot(&self, c: &Caret) -> Option<(f32, f32)> {
        let gi = c.gi?;
        let g = self.glyph(gi);
        if g.file != Some(c.pos.file) || !editable(g) { return None; }
        let text = self.world.text_of(c.pos.file)?;
        let (a, b) = (g.e as usize, c.pos.off);
        if b <= a || b > text.len() { return None; }
        // 앞 글자와 커서 사이에 문단 나눔이 있고 글자는 없어야 하며, 커서 뒤로도 그 줄에 글이 없어야 한다
        if !edit::blank_gap(&text, a, b) { return None; }
        let rest = text[b..].trim_start_matches([' ', '\t', '\r', ']', '*', '_', ';']);
        if !(rest.is_empty() || rest.starts_with('\n')) { return None; }
        // 앞 문단의 마지막 줄: 줄의 왼쪽 끝과, 그 윗줄과의 간격
        let start = edit::para_range(&text, g.s as usize).map(|r| r.0).unwrap_or(0) as u32;
        let near = g.size * 0.4;
        let (mut x, mut pitch) = (g.x0, g.size * 1.45);
        let mut i = gi;
        while i > 0 {
            i -= 1;
            let p = self.glyph(i);
            if p.page != g.page || p.file != g.file || p.s < start || p.s > g.s { break; }
            if (p.y - g.y).abs() < near { x = x.min(p.x0); continue; }
            if p.y < g.y && g.y - p.y < g.size * 3.0 { pitch = g.y - p.y; }
            break;
        }
        Some((x, g.y + pitch + g.size * 0.45))
    }

    fn hint(&self) -> Option<(u32, f32, f32)> { self.caret.map(|c| (c.page, c.x, c.y)) }

    // ───────────── 마우스

    fn click(&mut self, page: usize, x: f32, y: f32, extend: bool, dbl: bool, tpl: bool) {
        self.goal_x = None;
        let Some((gi, _inside)) = self.hit(page, x, y) else {
            if !extend { self.lock = None; }
            return;
        };
        let g = self.glyph(gi).clone();
        if g.kind == K_MATH && !extend {
            if let Some(file) = g.file { self.math_open(file, g.s as usize..g.e as usize, (g.page, g.x0, g.y, g.size)); }
            return;
        }
        if !editable(&g) {
            if extend { return; }
            // 같은 줄에서 이어진 못 고치는 글자들을 묶어 보여 준다
            let (mut a, mut b) = (gi, gi);
            while a > 0 { let p = self.glyph(a - 1); if p.line == g.line && !editable(p) { a -= 1; } else { break; } }
            while b + 1 < self.ix.glyphs.len() { let n = self.glyph(b + 1); if n.line == g.line && !editable(n) { b += 1; } else { break; } }
            let (ga, gb) = (self.glyph(a), self.glyph(b));
            let reason = if g.kind == K_LOCK || g.kind == K_NONE {
                "템플릿이 자동으로 만들어 넣는 글(쪽 번호·차례·머리말·꾸민 표제어·갈래 이름 등)이어서, 원고에서 고칠 자리를 정확히 찾을 수 없습니다.".to_string()
            } else { "이 글자는 지면에서 고칠 수 없습니다.".to_string() };
            self.lock = Some(Lock { page: g.page, x: ga.x0.min(gb.x0), y: g.y - g.size * 0.9, w: (gb.x1 - ga.x0).abs().max(2.0), h: g.size * 1.25, reason });
            self.caret = None; self.anchor = None;
            return;
        }
        self.lock = None;
        let bounds = self.char_bounds(&g);
        let frac = if g.x1 > g.x0 { ((x - g.x0) / (g.x1 - g.x0)).clamp(0.0, 1.0) } else { 0.0 };
        let idx = (frac * (bounds.len() - 1) as f32).round() as usize;
        let off = bounds[idx.min(bounds.len() - 1)];
        let new = self.caret_on(gi, off);
        if tpl {
            if let Some(t) = self.world.text_of(new.pos.file) {
                if let Some((s, e)) = edit::para_range(&t, off) {
                    self.caret = Some(new);
                    self.select(new.pos.file, s, e);
                    return;
                }
            }
        }
        if dbl && charlevel(&g) {
            if let Some(t) = self.world.text_of(new.pos.file) {
                let (ws, we) = edit::word_at(&t, off.min(g.e as usize - 1).max(g.s as usize));
                let (ws, we) = (ws.max(g.node_start(&t)), we);
                if we > ws {
                    self.anchor = Some(Pos { file: new.pos.file, off: ws });
                    self.caret = Some(self.locate(Pos { file: new.pos.file, off: we }, true, Some((g.page, x, g.y))));
                    return;
                }
            }
        }
        if extend {
            let base = self.anchor.or(self.caret.map(|c| c.pos));
            match base {
                Some(b) if b.file == new.pos.file => { self.anchor = Some(b); }
                Some(_) => { self.msg = Some(("다른 원고 파일에 걸쳐서는 선택할 수 없습니다.".into(), "warn")); return; }
                None => {}
            }
        } else { self.anchor = None; }
        self.caret = Some(new);
        if self.anchor == Some(new.pos) { self.anchor = None; }
    }

    // ───────────── 글자판 이동

    fn next_editable(&self, gi: usize, fwd: bool) -> Option<usize> {
        let n = self.ix.glyphs.len();
        let mut i = gi;
        for _ in 0..6000 {
            if fwd { i += 1; if i >= n { return None; } } else { if i == 0 { return None; } i -= 1; }
            if editable(&self.ix.glyphs[i]) { return Some(i); }
        }
        None
    }

    fn step(&self, c: &Caret, fwd: bool) -> Option<Caret> {
        let gi = c.gi?;
        let g = self.glyph(gi);
        let same = g.file == Some(c.pos.file);
        let (s, e) = (g.s as usize, g.e as usize);
        let within = |g: &G, gi: usize, off: usize, fwd: bool| -> Caret {
            let b = self.char_bounds(g);
            let t = if fwd { b.iter().copied().find(|&x| x > off).unwrap_or(g.e as usize) }
                    else { b.iter().rev().copied().find(|&x| x < off).unwrap_or(g.s as usize) };
            self.caret_on(gi, t)
        };
        if fwd {
            if same && c.pos.off >= s && c.pos.off < e { return Some(within(g, gi, c.pos.off, true)); }
            let n = self.next_editable(gi, true)?;
            let ng = self.glyph(n);
            let contiguous = ng.file == Some(c.pos.file) && ng.s as usize == c.pos.off;
            let same_spot = ng.line == g.line && (ng.x0 - c.x).abs() < 0.05;
            if contiguous || same_spot { Some(within(ng, n, ng.s as usize, true)) } else { Some(self.caret_on(n, ng.s as usize)) }
        } else {
            if same && c.pos.off > s && c.pos.off <= e { return Some(within(g, gi, c.pos.off, false)); }
            let p = self.next_editable(gi, false)?;
            let pg = self.glyph(p);
            let contiguous = pg.file == Some(c.pos.file) && pg.e as usize == c.pos.off;
            let same_spot = pg.line == g.line && (pg.x1 - c.x).abs() < 0.05;
            if contiguous || same_spot { Some(within(pg, p, pg.e as usize, false)) } else { Some(self.caret_on(p, pg.e as usize)) }
        }
    }

    fn line_span(&self, gi: usize) -> (usize, usize) {
        let line = self.glyph(gi).line;
        let (mut a, mut b) = (gi, gi);
        while a > 0 && self.glyph(a - 1).line == line { a -= 1; }
        while b + 1 < self.ix.glyphs.len() && self.glyph(b + 1).line == line { b += 1; }
        (a, b)
    }

    fn vertical(&self, c: &Caret, down: bool) -> Option<Caret> {
        let goal = self.goal_x.unwrap_or(c.x);
        let mut page = c.page as usize;
        let mut cur_y = c.y;
        for _ in 0..3 {
            let &(a, b) = self.ix.page_ranges.get(page)?;
            // 줄마다 (y, xmin, xmax, 첫 글리프, 끝 글리프)
            let mut best: Option<(f32, usize, usize)> = None;
            let mut i = a;
            while i < b {
                let line = self.ix.glyphs[i].line;
                let mut j = i;
                let (mut x0, mut x1, mut any) = (f32::MAX, f32::MIN, false);
                while j < b && self.ix.glyphs[j].line == line {
                    let g = &self.ix.glyphs[j];
                    if editable(g) { any = true; x0 = x0.min(g.x0); x1 = x1.max(g.x1); }
                    j += 1;
                }
                if any {
                    let y = self.ix.glyphs[i].y;
                    let dy = if down { y - cur_y } else { cur_y - y };
                    if dy > 0.6 {
                        let dx = if goal < x0 - 4.0 { x0 - goal } else if goal > x1 + 4.0 { goal - x1 } else { 0.0 };
                        let sc = dy + dx * 3.0;
                        if best.map_or(true, |bst| sc < bst.0) { best = Some((sc, i, j)); }
                    }
                }
                i = j;
            }
            if let Some((_, i, j)) = best {
                let mut pick: Option<(f32, usize)> = None;
                for k in i..j {
                    let g = &self.ix.glyphs[k];
                    if !editable(g) { continue; }
                    let d = if goal < g.x0 { g.x0 - goal } else if goal > g.x1 { goal - g.x1 } else { 0.0 };
                    if pick.map_or(true, |p| d < p.0) { pick = Some((d, k)); }
                }
                let (_, k) = pick?;
                let g = &self.ix.glyphs[k];
                let bounds = self.char_bounds(g);
                let frac = if g.x1 > g.x0 { ((goal - g.x0) / (g.x1 - g.x0)).clamp(0.0, 1.0) } else { 0.0 };
                let idx = (frac * (bounds.len() - 1) as f32).round() as usize;
                return Some(self.caret_on(k, bounds[idx]));
            }
            if down { page += 1; cur_y = -1.0e6; } else { if page == 0 { return None; } page -= 1; cur_y = 1.0e6; }
        }
        None
    }

    /// Ctrl+←/→: 낱말 단위로 옮긴다. 왼쪽은 낱말의 처음으로, 오른쪽은 다음 낱말의 처음으로.
    fn word_step(&self, c: &Caret, fwd: bool) -> Option<Caret> {
        let text = self.world.text_of(c.pos.file)?;
        let class = |ch: char| if ch.is_whitespace() { 0u8 } else if ch.is_alphanumeric() || ch == '\'' || ch == '’' { 2 } else { 1 };
        let mut cur = *c;
        let (mut seen, mut spaced, mut moved) = (0u8, false, false);
        for _ in 0..300 {
            let Some(nx) = self.step(&cur, fwd) else { break };
            let (lo, hi) = if fwd { (cur.pos.off, nx.pos.off) } else { (nx.pos.off, cur.pos.off) };
            let chunk = if nx.pos.file == cur.pos.file && hi > lo && hi - lo <= 64 { text.get(lo..hi) } else { None };
            // 글이 이어지지 않는 자리(다른 글 상자): 아직 안 움직였으면 거기까지만
            let Some(chunk) = chunk else { if !moved { cur = nx; moved = true; } break };
            let cls = if fwd { chunk.chars().next() } else { chunk.chars().next_back() }.map(class).unwrap_or(0);
            if cls == 0 {
                if !fwd && seen != 0 { break; }
                spaced = true;
            } else {
                if fwd && spaced && moved { break; }
                if seen != 0 && seen != cls { break; }
                seen = cls;
            }
            cur = nx; moved = true;
        }
        moved.then_some(cur)
    }

    fn doc_end(&self, last: bool) -> Option<Caret> {
        let n = self.ix.glyphs.len();
        if last { (0..n).rev().find(|&i| editable(self.glyph(i))).map(|i| self.caret_on(i, self.glyph(i).e as usize)) }
        else { (0..n).find(|&i| editable(self.glyph(i))).map(|i| self.caret_on(i, self.glyph(i).s as usize)) }
    }

    /// Ctrl+↑/↓: 문단의 처음으로 / 다음 문단의 처음으로.
    fn para_step(&self, c: &Caret, down: bool) -> Option<Caret> {
        let text = self.world.text_of(c.pos.file)?;
        let (s, e) = edit::para_range(&text, c.pos.off)?;
        if down {
            let end = self.locate(Pos { file: c.pos.file, off: e }, true, self.hint());
            return self.step(&end, true);
        }
        if c.pos.off > s { return Some(self.locate(Pos { file: c.pos.file, off: s }, false, self.hint())); }
        let prev = self.step(c, false)?;
        let t2 = self.world.text_of(prev.pos.file)?;
        let (s2, _) = edit::para_range(&t2, prev.pos.off)?;
        Some(self.locate(Pos { file: prev.pos.file, off: s2 }, false, Some((prev.page, prev.x, prev.y))))
    }

    fn mv(&mut self, dir: &str, shift: bool) {
        let Some(c) = self.caret else { return };
        let sel = self.sel_range();
        let new = match dir {
            "left" => {
                if !shift && sel.is_some() { let (a, _) = sel.unwrap(); Some(self.locate(Pos { file: c.pos.file, off: a }, false, self.hint())) }
                else { self.step(&c, false) }
            }
            "right" => {
                if !shift && sel.is_some() { let (_, b) = sel.unwrap(); Some(self.locate(Pos { file: c.pos.file, off: b }, true, self.hint())) }
                else { self.step(&c, true) }
            }
            "wordleft" => self.word_step(&c, false),
            "wordright" => self.word_step(&c, true),
            "docstart" => self.doc_end(false),
            "docend" => self.doc_end(true),
            "paraup" => self.para_step(&c, false),
            "paradown" => self.para_step(&c, true),
            "up" => self.vertical(&c, false),
            "down" => self.vertical(&c, true),
            "home" | "end" => c.gi.and_then(|gi| {
                let (a, b) = self.line_span(gi);
                if dir == "home" { (a..=b).find(|&i| editable(self.glyph(i))).map(|i| self.caret_on(i, self.glyph(i).s as usize)) }
                else { (a..=b).rev().find(|&i| editable(self.glyph(i))).map(|i| self.caret_on(i, self.glyph(i).e as usize)) }
            }),
            _ => None,
        };
        if matches!(dir, "up" | "down") { if self.goal_x.is_none() { self.goal_x = Some(c.x); } } else { self.goal_x = None; }
        let Some(new) = new else { return };
        if shift {
            if new.pos.file != c.pos.file {
                self.msg = Some(("다른 원고 파일에 걸쳐서는 선택할 수 없습니다.".into(), "warn"));
                return;
            }
            if self.anchor.is_none() { self.anchor = Some(c.pos); }
        } else { self.anchor = None; }
        self.caret = Some(new);
        if self.anchor == Some(new.pos) { self.anchor = None; }
        self.lock = None;
    }

    /// 원고의 구간을 선택한다(시작 = 고정점, 끝 = 커서).
    fn select(&mut self, file: FileId, s: usize, e: usize) {
        let hint = self.hint();
        self.anchor = Some(Pos { file, off: s });
        self.caret = Some(self.locate(Pos { file, off: e }, true, hint));
        if s == e { self.anchor = None; }
        self.lock = None;
    }

    /// Ctrl+A: 커서가 든 글 상자 전체를 선택한다.
    fn select_all(&mut self) {
        let Some(c) = self.caret else {
            self.msg = Some(("먼저 고칠 자리를 눌러 커서를 놓아 주세요.".into(), "info"));
            return;
        };
        let Some(text) = self.world.text_of(c.pos.file) else { return };
        if let Some((s, e)) = edit::block_range(&text, c.pos.off) { self.select(c.pos.file, s, e); }
    }

    // ───────────── 찾기·바꾸기

    /// 지면에서 글을 찾는다. 돌려주는 것은 찾은 곳마다 걸린 글리프들(지면 순서).
    /// 공백은 몇 칸이든 한 칸으로 보고, 줄이 바뀌는 자리는 공백이 있든 없든 맞는 것으로 본다.
    fn hits(&self, q: &str, case: bool) -> Vec<Vec<usize>> {
        let fold = |c: char| if case { c } else { c.to_lowercase().next().unwrap_or(c) };
        let mut pat: Vec<char> = vec![];
        for c in q.trim().chars() {
            if c.is_whitespace() { if pat.last() != Some(&' ') { pat.push(' '); } } else { pat.push(fold(c)); }
        }
        let mut out = vec![];
        if pat.is_empty() { return out; }
        for &(a, b) in &self.ix.page_ranges {
            let mut s: Vec<(char, usize)> = Vec::with_capacity(b - a + 16);
            let mut line = u32::MAX;
            for gi in a..b {
                let g = &self.ix.glyphs[gi];
                if g.line != line {
                    if line != u32::MAX && s.last().is_some_and(|l| l.0 != ' ') { s.push((SOFT, gi)); }
                    line = g.line;
                }
                for c in self.ix.text_of(gi).chars() {
                    if c.is_whitespace() {
                        match s.last_mut() {
                            Some(l) if l.0 == SOFT => l.0 = ' ',
                            Some(l) if l.0 != ' ' => s.push((' ', gi)),
                            _ => {}
                        }
                    } else { s.push((fold(c), gi)); }
                }
            }
            let mut i = 0;
            while i < s.len() {
                if s[i].0 != pat[0] { i += 1; continue; }
                let (mut x, mut y) = (i, 0);
                let mut gis: Vec<usize> = vec![];
                while y < pat.len() && x < s.len() {
                    let (c, gi) = s[x];
                    if c == SOFT { if pat[y] == ' ' { y += 1; } x += 1; continue; }
                    if c != pat[y] { break; }
                    if c != ' ' && gis.last() != Some(&gi) { gis.push(gi); }
                    x += 1; y += 1;
                }
                if y == pat.len() && !gis.is_empty() {
                    out.push(gis);
                    if out.len() >= 3000 { return out; }
                    i = x.max(i + 1);
                } else { i += 1; }
            }
        }
        out
    }

    /// 찾은 곳이 원고의 한 구간으로 이어지면 그 구간.
    fn hit_range(&self, gis: &[usize]) -> Option<(FileId, usize, usize)> {
        let f = self.glyph(*gis.first()?).file?;
        let (mut s, mut e) = (usize::MAX, 0);
        for &gi in gis {
            let g = self.glyph(gi);
            if !editable(g) || g.file != Some(f) { return None; }
            s = s.min(g.s as usize); e = e.max(g.e as usize);
        }
        (e > s).then_some((f, s, e))
    }

    /// 찾은 곳의 원고 글이 지면의 글과 글자 그대로 같은지(사이에 꾸밈 표식이나 다른 요소가 끼지 않았는지).
    fn hit_clean(&self, gis: &[usize], file: FileId, s: usize, e: usize) -> bool {
        let Some(text) = self.world.text_of(file) else { return false };
        let Some(src) = text.get(s..e) else { return false };
        let strip = |t: &str| t.chars().filter(|c| !c.is_whitespace() && *c != '\\').collect::<String>();
        let page: String = gis.iter().map(|&gi| self.ix.text_of(gi)).collect();
        strip(src) == strip(&page)
    }

    fn hit_rects(&self, gis: &[usize]) -> Vec<Value> {
        let mut rects = vec![];
        let mut cur: Option<(u32, u32, f32, f32, f32, f32)> = None; // page, line, x0, x1, y, size
        for &gi in gis {
            let g = self.glyph(gi);
            match &mut cur {
                Some(c) if c.0 == g.page && c.1 == g.line => { c.2 = c.2.min(g.x0); c.3 = c.3.max(g.x1); c.5 = c.5.max(g.size); }
                _ => {
                    if let Some(c) = cur.take() { rects.push(json!([c.0, c.2, c.4 - c.5 * 0.88, c.3 - c.2, c.5 * 1.2])); }
                    cur = Some((g.page, g.line, g.x0, g.x1, g.y, g.size));
                }
            }
        }
        if let Some(c) = cur { rects.push(json!([c.0, c.2, c.4 - c.5 * 0.88, c.3 - c.2, c.5 * 1.2])); }
        rects
    }

    /// 화면의 찾기 창에 보낼 결과.
    pub fn find(&self, q: &str, case: bool) -> Value {
        let hits = self.hits(q, case);
        let list: Vec<Value> = hits.iter().map(|h| json!({
            "page": self.glyph(h[0]).page,
            "rects": self.hit_rects(h),
            "ok": self.hit_range(h).is_some(),
        })).collect();
        json!({ "hits": list, "rev": self.rev })
    }

    /// `i`번째 찾은 곳을 선택한다. 지면에서 고칠 수 없는 글이면 선택하지 않는다.
    fn find_select(&mut self, q: &str, case: bool, i: usize) -> bool {
        let hits = self.hits(q, case);
        let Some(h) = hits.get(i) else { return false };
        match self.hit_range(h) {
            Some((f, s, e)) => {
                let g = self.glyph(h[0]);
                // 같은 원고 글이 여러 곳에 찍히는 경우(템플릿)에도 찾은 그 자리에 커서가 놓이도록
                self.caret = Some(Caret { pos: Pos { file: f, off: s }, aff_end: false, gi: Some(h[0]), page: g.page, x: g.x0, y: g.y, size: g.size });
                self.select(f, s, e);
                true
            }
            None => {
                self.caret = None; self.anchor = None;
                self.msg = Some(("찾은 글이 템플릿이 만든 글이거나 여러 요소에 걸쳐 있어, 지면에서 바로 바꿀 수 없습니다.".into(), "info"));
                false
            }
        }
    }

    fn replace_one(&mut self, q: &str, case: bool, i: usize, with: &str) {
        if !self.find_select(q, case, i) { return; }
        self.apply(0, true, |w| edit::insert(w, with));
    }

    fn replace_all(&mut self, q: &str, case: bool, with: &str) {
        let hits = self.hits(q, case);
        let mut by_file: Vec<(FileId, Vec<(usize, usize)>)> = vec![];
        let mut skipped = 0usize;
        for h in &hits {
            match self.hit_range(h) {
                Some((f, s, e)) if self.hit_clean(h, f, s, e) => {
                    match by_file.iter_mut().find(|x| x.0 == f) { Some(x) => x.1.push((s, e)), None => by_file.push((f, vec![(s, e)])) }
                }
                _ => skipped += 1,
            }
        }
        let mut done = 0usize;
        for (file, mut rs) in by_file {
            rs.sort(); rs.dedup();
            let Some(before) = self.world.text_of(file) else { continue };
            let mut w = Work::new(before.clone(), 0, 0);
            let (mut n, mut floor) = (0usize, usize::MAX);
            for &(s, e) in rs.iter().rev() {
                if e > floor { continue; }
                let mut t = w.clone();
                t.anchor = s; t.caret = e;
                if edit::insert(&mut t, with).is_ok() { w = t; n += 1; floor = s; } else { skipped += 1; }
            }
            if n == 0 { continue; }
            match self.try_text(file, &w.text) {
                Ok(()) => {
                    self.push_undo(Step { file, before, after: w.text, caret_before: None, caret_after: None, kind: 0, time: Instant::now() });
                    done += n;
                }
                Err(_) => skipped += n,
            }
        }
        if done > 0 { self.caret = None; self.anchor = None; }
        let mut m = crate::lang::f("{0}곳을 바꿨습니다.", &[&done]);
        if skipped > 0 { m.push(' '); m.push_str(&crate::lang::f("{0}곳은 지면에서 바로 바꿀 수 없어 건너뛰었습니다.", &[&skipped])); }
        self.msg = Some((m, if done == 0 && skipped > 0 { "warn" } else { "info" }));
    }

    /// Claude에게 알려 줄 '지금 보는 자리': 주 파일, 보고 있는 쪽의 글이 나온 원고 자리, 선택한 글·커서.
    pub fn ai_context(&self, page: Option<usize>) -> String {
        let rel = |f: FileId| f.vpath().get_without_slash().to_string();
        let line = |f: FileId, off: usize| self.world.source_of(f).and_then(|s| s.lines().byte_to_line(off.min(s.text().len()))).unwrap_or(0) + 1;
        let mut out = format!("- Main file: `{}`\n", rel(self.world.main));
        if let Some(p) = page {
            out.push_str(&format!("- The page in view is page {} of {} of the typeset document (counted from the first sheet, not the printed page number).\n", p + 1, self.ix.page_ranges.len()));
            if let Some((f, s, e)) = self.ai_page_span(p) {
                out.push_str(&format!("- Most of the text on that page comes from `{}`, around lines {}-{}.\n", rel(f), line(f, s), line(f, e)));
            }
        }
        if let (Some((s, e)), Some(c)) = (self.sel_range(), self.caret) {
            let f = c.pos.file;
            if let Some(text) = self.world.text_of(f) {
                let mut sel: String = text[s..e.min(text.len())].chars().take(1500).collect();
                if sel.len() < e - s { sel.push('…'); }
                out.push_str(&format!("- The user selected this text in `{}` (lines {}-{}); the instruction is most likely about it:\n<<<SELECTED\n{}\nSELECTED>>>\n", rel(f), line(f, s), line(f, e), sel));
            }
        } else if let Some(c) = self.caret {
            out.push_str(&format!("- The text cursor is in `{}` at line {}.\n", rel(c.pos.file), line(c.pos.file, c.pos.off)));
        }
        out
    }

    /// 그 쪽에 찍힌 글자들이 가장 많이 나온 원고 자리: (파일, 시작, 끝). 머리글처럼 멀리 떨어진 자리는 뺀다.
    fn ai_page_span(&self, page: usize) -> Option<(FileId, usize, usize)> {
        let &(a, b) = self.ix.page_ranges.get(page)?;
        let mut by_file: Vec<(FileId, Vec<(usize, usize)>)> = vec![];
        for g in &self.ix.glyphs[a..b] {
            let Some(f) = g.file else { continue };
            if !editable(g) || !self.world.in_project(f) { continue; }
            match by_file.iter_mut().find(|x| x.0 == f) { Some(x) => x.1.push((g.s as usize, g.e as usize)), None => by_file.push((f, vec![(g.s as usize, g.e as usize)])) }
        }
        let (file, mut spans) = by_file.into_iter().max_by_key(|x| x.1.len())?;
        spans.sort();
        // 2,000바이트 넘게 떨어진 자리에서 끊어, 글자가 가장 많은 덩어리를 고른다
        let mut best = (0usize, 0usize, 0usize);
        let mut cur = (spans[0].0, spans[0].1, 0usize);
        for &(s, e) in &spans {
            if s > cur.1 + 2000 { if cur.2 > best.2 { best = cur; } cur = (s, e, 0); }
            cur.1 = cur.1.max(e); cur.2 += 1;
        }
        if cur.2 > best.2 { best = cur; }
        Some((file, best.0, best.1))
    }

    /// Claude Code가 디스크에서 고친 파일을 읽어 들이고 다시 조판한다. 바뀐 파일의 고치기 전 모습은 `orig`에 모은다.
    /// 조판이 되면 Ok(바뀐 것이 있는지), 안 되면 Err(조판 오류).
    pub fn ai_sync(&mut self, orig: &mut Vec<Before>) -> Result<bool, String> {
        self.flush_comp();
        for b in self.world.sync_disk() {
            if let Some(t) = &b.text {
                if !self.ix_src.iter().any(|(f, _)| *f == b.id) { self.ix_src.push((b.id, t.clone())); }
            }
            if !orig.iter().any(|o| o.id == b.id) { orig.push(b); }
        }
        if orig.is_empty() { return Ok(false); }
        self.world.forget_failed();
        if self.compile().is_ok() { return Ok(true); }
        // 오류를 자리와 함께 적는다(Claude가 이것을 보고 고친다)
        let errs = typst::compile::<PagedDocument>(&self.world).output.err().unwrap_or_default();
        let list: Vec<String> = errs.iter().take(3).map(|d| translate(&self.world, d).detail).collect();
        Err(list.join("\n"))
    }

    /// 고친 것을 받아들인다: 실행 취소 한 번으로 되돌릴 수 있게 남기고, 바뀐 곳 목록과 남긴 걸음 수를 돌려준다.
    pub fn ai_accept(&mut self, orig: &[Before]) -> (Vec<Value>, usize) {
        self.caret = None; self.anchor = None; self.lock = None; self.elem = None;
        let (mut list, mut steps) = (vec![], 0);
        for b in orig {
            let name = b.id.vpath().get_without_slash().to_string();
            let Some(old) = &b.text else { list.push(json!({ "file": name, "data": true })); continue };
            let new = self.world.text_of(b.id).unwrap_or_default();
            if *old == new { continue; }
            for (a, c) in crate::ai::hunks(old, &new) { list.push(json!({ "file": name, "old": a, "new": c })); }
            self.push_undo(Step { file: b.id, before: old.clone(), after: new, caret_before: None, caret_after: None, kind: if steps == 0 { 0 } else { LINKED }, time: Instant::now() });
            steps += 1;
        }
        (list, steps)
    }

    /// AI가 고치기 전의 파일들을 자료 폴더의 backup 에 남긴다(저장할 때의 백업과 같은 자리, 이름 끝에 -ai).
    pub fn ai_backup(&self, orig: &[Before]) {
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
        let name: String = self.title.chars().map(|c| if r#"\/:*?"<>|"#.contains(c) { '_' } else { c }).collect();
        let dir = crate::data_dir().join("backup").join(name).join(format!("{stamp}-ai"));
        for b in orig {
            let path = dir.join(b.id.vpath().get_without_slash());
            if let Some(parent) = path.parent() { let _ = std::fs::create_dir_all(parent); }
            let _ = std::fs::write(&path, &b.bytes[..]);
        }
    }

    /// 고친 것을 모두 버린다: 디스크와 메모리를 고치기 전으로 돌리고 다시 조판한다.
    pub fn ai_discard(&mut self, orig: &[Before], steps: usize) -> Result<(), String> {
        for b in orig {
            if b.text.is_some() && !self.ix_src.iter().any(|(f, _)| *f == b.id) {
                if let Some(now) = self.world.text_of(b.id) { self.ix_src.push((b.id, now)); }
            }
            self.world.restore(b)?;
        }
        for _ in 0..steps { self.undo.pop(); }
        self.caret = None; self.anchor = None; self.lock = None; self.elem = None;
        self.compile()
    }

    /// 고친 직후 그대로인지(그 뒤로 원고에 손대지 않았는지). 그럴 때만 통째로 되돌린다.
    pub fn ai_untouched(&self, steps: usize) -> bool {
        !self.is_dirty() && self.redo.is_empty() && self.undo.len() >= steps
            && self.undo[self.undo.len() - steps..].iter().enumerate().all(|(i, st)| st.kind == if i == 0 { 0 } else { LINKED })
    }

    fn sel_range(&self) -> Option<(usize, usize)> {
        let c = self.caret?; let a = self.anchor?;
        if a.file != c.pos.file || a.off == c.pos.off { return None; }
        Some((a.off.min(c.pos.off), a.off.max(c.pos.off)))
    }

    // ───────────── 요소(통째로 지우기·옮기기)

    fn pick(&mut self, page: usize, x: f32, y: f32) {
        self.caret = None; self.anchor = None; self.lock = None; self.elem = None;
        let Some((gi, _)) = self.hit_any(page, x, y) else { return };
        // 이 글자가 원고 어디에서 왔는지: 모르면 같은 줄의 가까운 글자를 따른다
        let mut at: Option<(FileId, usize)> = None;
        let line = self.glyph(gi).line;
        for d in 0..80usize {
            for i in [gi.checked_sub(d), gi.checked_add(d)].into_iter().flatten() {
                if let Some(g) = self.ix.glyphs.get(i) {
                    if g.line != line && d > 0 { continue; }
                    if let Some(f) = g.file { if self.world.in_project(f) { at = Some((f, g.s as usize)); break; } }
                }
            }
            if at.is_some() { break; }
        }
        let Some((file, pos)) = at else {
            self.msg = Some(("이 글자가 원고의 어느 요소에서 왔는지 찾지 못했습니다.".into(), "warn"));
            return;
        };
        let text = self.world.text_of(file).unwrap_or_default();
        match edit::elem_chain(&text, pos).into_iter().next() {
            Some(e) => {
                self.elem = Some(ElemSel { file, range: e.range, name: e.name, at: (page as u32, x, y), bx: None });
                self.refresh_box(None);
            }
            None => self.msg = Some(("이 글은 따로 떼어 낼 요소가 아닙니다. 글자를 끌어서 선택해 지워 주세요.".into(), "info")),
        }
    }

    // ───────────── 표의 줄·칸

    /// 표·격자 `call`의 (col, row) 칸이 지면에 놓인 자리: (쪽, x, y, 너비, 높이). 커서가 있는 쪽 둘레에서 찾는다.
    fn cell_rect(&self, file: FileId, call: &std::ops::Range<usize>, col: usize, row: usize, near: usize) -> Option<(u32, f32, f32, f32, f32)> {
        let n = self.doc.pages().len();
        for p in [Some(near), near.checked_add(1), near.checked_sub(1)].into_iter().flatten().filter(|p| *p < n) {
            for b in self.page_boxes(p) {
                if b.grid.as_ref().is_some_and(|g| g.0 == file && g.1 == *call) {
                    let (cw, rh) = (b.col_widths(), b.row_heights());
                    if col < cw.len() && row < rh.len() { return Some((b.page, b.lefts[col], b.tops[row], cw[col], rh[row])); }
                }
            }
        }
        None
    }

    /// 커서가 표의 빈 칸에 있으면(글자가 없어 자리를 알 수 없다) 그 칸의 자리: (쪽, x, 기준선 y).
    fn empty_cell_spot(&self, c: &Caret) -> Option<(u32, f32, f32)> {
        // 커서가 제 글자 곁에 있으면 빈 칸이 아니다
        if let Some(g) = c.gi.map(|gi| self.glyph(gi)) {
            if g.file == Some(c.pos.file) && (g.s as usize..=g.e as usize).contains(&c.pos.off) { return None; }
        }
        let text = self.world.text_of(c.pos.file)?;
        let at = edit::table_where(&text, c.pos.off).filter(|t| t.empty)?;
        let (page, x, y, w, h) = self.cell_rect(c.pos.file, &at.call, at.col, at.row, c.page as usize)?;
        Some((page, x + (w / 2.0).min(5.0), y + h / 2.0 + c.size * 0.35))
    }

    /// 표의 빈 칸을 눌렀으면 그 칸에 커서를 놓는다(빈 칸에는 누를 글자가 없다).
    fn empty_cell_click(&mut self, page: usize, x: f32, y: f32) -> bool {
        let boxes = self.page_boxes(page);
        let Some(b) = boxes.iter().filter(|b| b.grid.is_some() && b.has(x, y)).max_by_key(|b| b.depth) else { return false };
        let (cw, rh) = (b.col_widths(), b.row_heights());
        let (Some(col), Some(row)) = ((0..cw.len()).rev().find(|&i| x >= b.lefts[i]), (0..rh.len()).rev().find(|&i| y >= b.tops[i])) else { return false };
        let (x0, x1, y0, y1) = (b.lefts[col], b.lefts[col] + cw[col], b.tops[row], b.tops[row] + rh[row]);
        // 그 칸에 글자가 있으면 보통의 누르기다
        let n = self.ix.glyphs.len();
        if self.ix.glyphs[b.g0.min(n)..b.g1.min(n)].iter().any(|g| { let gx = (g.x0 + g.x1) / 2.0; gx >= x0 && gx <= x1 && g.y >= y0 && g.y - g.size * 0.5 <= y1 }) { return false; }
        let Some((file, range)) = b.grid.clone() else { return false };
        let Some(pos) = self.world.text_of(file).and_then(|t| edit::table_cell(&t, &range, col, row)).map(|v| v.0) else { return false };
        self.lock = None; self.anchor = None; self.elem = None;
        self.caret = Some(self.locate(Pos { file, off: pos }, false, Some((page as u32, x, y))));
        true
    }

    // ───────────── 그림

    /// 누른 자리에 놓인 그림의 원고 자리(여럿이 겹치면 가장 작은 것).
    fn image_at(&self, page: usize, x: f32, y: f32) -> Option<(FileId, std::ops::Range<usize>)> {
        self.page_boxes(page).into_iter().filter(|b| b.img && b.shape.is_some() && x >= b.x && x <= b.x + b.w && y >= b.y && y <= b.y + b.h)
            .min_by(|p, q| (p.w * p.h).partial_cmp(&(q.w * q.h)).unwrap()).and_then(|b| b.shape)
    }

    /// 그림을 눌러 고른다. 글자 위를 눌렀으면 false(그림을 고르지 않는다).
    fn pick_image(&mut self, page: usize, x: f32, y: f32) -> bool {
        if self.hit(page, x, y).is_some_and(|h| h.1) { return false; }
        let Some((file, range)) = self.image_at(page, x, y) else { return false };
        self.caret = None; self.anchor = None; self.lock = None;
        self.elem = Some(ElemSel { file, range: range.clone(), name: "image".into(), at: (page as u32, x, y), bx: None });
        self.refresh_box(None);
        // 템플릿 함수가 그린 그림이면 그 함수를 부른 자리를 고른 요소로 삼는다(이 곳만 바꿀 수 있게).
        // 그림에는 부른 자리의 흔적이 없어서, 같은 부름이 함께 찍어 낸 가까운 글자(제목 등)로 찾는다.
        let fname = self.world.text_of(file).and_then(|t| edit::closure_name(&t, &range));
        let rect = self.elem.as_ref().and_then(|e| e.bx.as_ref()).map(|b| (b.x, b.y, b.w, b.h));
        if let (Some(fname), Some(rc)) = (fname, rect) {
            if let Some((sf, sr)) = self.site_of(page, rc, &fname) {
                self.elem = Some(ElemSel { file: sf, range: sr, name: fname, at: (page as u32, x, y), bx: None });
                self.refresh_box(Some((file, range, rc.0, rc.1)));
            }
        }
        true
    }

    /// 지면의 한 네모(그림) 가까이에 찍힌 글자들 가운데, 템플릿 함수 `fname`을 부른 자리에서 온 것을 찾아 그 부름을 돌려준다.
    fn site_of(&self, page: usize, rect: (f32, f32, f32, f32), fname: &str) -> Option<(FileId, std::ops::Range<usize>)> {
        let &(a, b) = self.ix.page_ranges.get(page)?;
        let (x, y, w, h) = rect;
        let mut cands: Vec<(f32, usize)> = (a..b).filter_map(|gi| {
            let g = &self.ix.glyphs[gi];
            g.file.filter(|f| self.world.in_project(*f))?;
            let (gx, gy) = ((g.x0 + g.x1) / 2.0, g.y - g.size * 0.3);
            let d = (x - gx).max(gx - x - w).max(0.0) + (y - gy).max(gy - y - h).max(0.0);
            (d < 200.0).then_some((d, gi))
        }).collect();
        cands.sort_by(|p, q| p.0.partial_cmp(&q.0).unwrap());
        // 같은 원고 조각에서 온 글자는 한 번만 본다
        let mut seen: Vec<(FileId, u32)> = vec![];
        for (_, gi) in cands {
            let g = &self.ix.glyphs[gi];
            let Some(f) = g.file else { continue };
            if seen.contains(&(f, g.node.0)) { continue; }
            seen.push((f, g.node.0));
            if seen.len() > 12 { break; }
            let Some(t) = self.world.text_of(f) else { continue };
            if let Some(e) = edit::elem_chain(&t, g.s as usize).into_iter().find(|e| e.name == fname) { return Some((f, e.range)); }
        }
        None
    }

    fn image_replace(&mut self, chosen: &str) {
        let target = self.elem.as_ref().and_then(|el| el.bx.as_ref().filter(|b| b.name == "image").map(|b| (el.file, el.range.start, b.file, b.range.clone())));
        let Some((efile, epos, dfile, drange)) = target else {
            self.msg = Some(("먼저 바꿀 그림을 눌러 골라 주세요.".into(), "warn"));
            return;
        };
        let def = self.world.text_of(dfile).unwrap_or_default();
        let same = efile == dfile;
        let site_text = if same { def.clone() } else { self.world.text_of(efile).unwrap_or_default() };
        let site = Some((site_text.as_str(), epos));
        let Some(old) = edit::image_path(&def, &drange, site) else {
            self.msg = Some(("이 그림의 파일 이름은 원고에 글자로 적혀 있지 않아 여기서 바꿀 수 없습니다.".into(), "warn"));
            return;
        };
        // 새 파일은 옛 그림과 같은 폴더에 둔다(이미 거기 있으면 그대로 쓴다)
        let base = self.world.path_of(dfile).and_then(|p| p.parent().map(|d| d.to_path_buf())).unwrap_or_else(|| self.world.root.clone());
        let old_abs = if old.starts_with('/') { self.world.root.join(old.trim_start_matches('/')) } else { base.join(&old) };
        let dir = old_abs.parent().map(|d| d.to_path_buf()).unwrap_or(base);
        let src = PathBuf::from(chosen);
        let Some(fname) = src.file_name().map(|n| n.to_string_lossy().to_string()) else { return };
        let mut dest = dir.join(&fname);
        let canon = |p: &Path| std::fs::canonicalize(p).ok();
        if canon(&src).is_none() {
            self.msg = Some(("고른 그림 파일을 읽지 못했습니다.".into(), "error"));
            return;
        }
        if canon(&src) != canon(&dest) {
            // 같은 이름의 다른 파일이 이미 있으면 이름을 달리해 넣는다
            if dest.exists() && std::fs::read(&dest).ok() != std::fs::read(&src).ok() {
                let stem = src.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                let ext = src.extension().map(|n| format!(".{}", n.to_string_lossy())).unwrap_or_default();
                for i in 2..200 { let c = dir.join(format!("{stem}-{i}{ext}")); if !c.exists() { dest = c; break; } }
            }
            if !dest.exists() {
                if std::fs::copy(&src, &dest).is_err() {
                    self.msg = Some(("고른 그림 파일을 문서 폴더로 복사하지 못했습니다.".into(), "error"));
                    return;
                }
            }
        }
        let name = dest.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or(fname);
        let new = match old.rfind('/') { Some(i) => format!("{}/{}", &old[..i], name), None => name };
        match edit::image_replace(&def, &drange, site, &new) {
            Ok(be) => {
                let (de, se): (Vec<edit::Edit>, Vec<edit::Edit>) = if same { (be.def.iter().chain(be.site.iter()).cloned().collect(), vec![]) } else { (be.def, be.site) };
                let ok = match (de.is_empty(), se.is_empty()) {
                    (false, true) => self.apply_file(dfile, edit::apply_edits(&def, &de)),
                    (true, false) => self.apply_file(efile, edit::apply_edits(&site_text, &se)),
                    (false, false) => self.apply_two(dfile, edit::apply_edits(&def, &de), efile, edit::apply_edits(&site_text, &se)),
                    (true, true) => false,
                };
                if ok {
                    if let Some(el) = self.elem.as_mut() {
                        let ee = if same { &de } else { &se };
                        el.range = edit::map_pos(ee, el.range.start)..edit::map_pos(ee, el.range.end);
                    }
                    self.refresh_box(None);
                }
            }
            Err(e) => self.msg = Some((e, "warn")),
        }
    }

    // ───────────── 상자·표의 너비

    fn page_boxes(&self, page: usize) -> Vec<Bx> {
        let (Some(p), Some(&(g, _))) = (self.doc.pages().get(page), self.ix.page_ranges.get(page)) else { return vec![] };
        let mut w = BoxWalk { world: &self.world, page: page as u32, g, out: vec![], pending: None };
        w.frame(&p.frame, typst::layout::Transform::identity(), None, None, 0);
        w.out
    }

    /// 골라 둔 요소의 상자를 지면에서 찾는다.
    /// `near`: 방금 고친 상자가 있으면 그 원고 자리와 지면 자리(같은 상자를 다시 찾는다).
    fn find_box(&self, el: &ElemSel, near: Option<(FileId, std::ops::Range<usize>, f32, f32)>) -> Option<BoxSel> {
        let page = el.at.0 as usize;
        let boxes = self.page_boxes(page);
        let (a, b) = (el.range.start as u32, el.range.end as u32);
        let inside = |g: &G| g.file == Some(el.file) && g.s >= a && g.s < b;
        let src_of = |bx: &Bx| bx.grid.clone().or(bx.shape.clone());
        let (px, py) = match &near { Some(n) => (n.2 + 1.0, n.3 + 1.0), None => (el.at.1, el.at.2) };
        
        // 1) 이 요소가 바로 그 상자(표·격자, 또는 채움·테두리가 있는 상자)
        let want = match &near { Some(n) => (n.0, n.1.clone()), None => (el.file, el.range.clone()) };
        let mut found: Option<(&Bx, (FileId, std::ops::Range<usize>))> =
            boxes.iter().filter(|x| src_of(x).is_some_and(|s| s == want))
                .min_by(|p, q| p.dist(px, py).partial_cmp(&q.dist(px, py)).unwrap()).map(|x| (x, want.clone()));
        // 2) 누른 자리를 품고 이 요소의 글만 담은 상자들(바깥 것부터)
        let mut inferred = false;
        if found.is_none() {
            let n = self.ix.glyphs.len();
            let mut cands: Vec<&Bx> = boxes.iter().filter(|x| x.has(px, py)).filter(|x| {
                let (mut any, mut ok) = (false, true);
                for g in &self.ix.glyphs[x.g0.min(n)..x.g1.min(n)] {
                    if g.file == Some(el.file) { if inside(g) { any = true; } else { ok = false; break; } }
                }
                any && ok
            }).collect();
            cands.sort_by_key(|x| x.depth);
            let own = self.world.text_of(el.file).and_then(|t| edit::resize_kind(&t, &el.range));
            if matches!(own, Some((_, false))) {
                // 이 요소가 바로 상자(채움·테두리가 없어 원고 자리가 지면에 남지 않은 것): 가장 바깥 묶음이 그 상자다
                found = cands.first().map(|x| (*x, (el.file, el.range.clone())));
            } else {
                // 이 요소가 그려 낸 상자(템플릿 함수가 만든 상자·표): 원고 자리를 아는 가장 바깥 것
                for x in &cands {
                    let Some(s) = src_of(x) else { continue };
                    if self.world.text_of(s.0).is_some_and(|t| edit::resize_kind(&t, &s.1).is_some()) {
                        found = Some((*x, s));
                        break;
                    }
                }
                // 채움도 테두리도 없어 출처가 남지 않은 상자: 이 요소가 부른 템플릿 함수의 본문이 곧 상자라면,
                // 이 요소의 글만 담은 가장 바깥 묶음이 그 상자다
                if found.is_none() {
                    // 그 묶음은 이 요소가 이 쪽에 찍은 글자를 빠짐없이 담아야 한다
                    // (틀이 따로 없는 상자는 묶음이 생기지 않아, 낱말 하나만 담은 작은 묶음이 걸릴 수 있다)
                    let count = |r: std::ops::Range<usize>| self.ix.glyphs[r.start.min(n)..r.end.min(n)].iter().filter(|g| inside(g)).count();
                    let total = self.ix.page_ranges.get(page).map(|&(a, b)| count(a..b)).unwrap_or(0);
                    if let (Some(x), Some(s)) = (cands.iter().find(|x| total > 0 && count(x.g0..x.g1) == total), self.fn_body(&el.name)) {
                        found = Some((*x, s));
                        inferred = true;
                    }
                }
            }
        }
        let (bx, (file, range)) = found?;
        let text = self.world.text_of(file)?;
        let (name, grid) = edit::resize_kind(&text, &range)?;
        let cols = if grid { bx.col_widths() } else { vec![] };
        let bounds = if cols.is_empty() { vec![] } else { (1..bx.lefts.len()).map(|i| bx.lefts[i] - bx.gutter / 2.0).collect() };
        let rows = if grid { bx.row_heights() } else { vec![] };
        let rbounds = if rows.is_empty() { vec![] } else { (1..bx.tops.len()).map(|i| bx.tops[i] - bx.rgutter / 2.0).collect() };
        // 같은 원고 자리에서 나온 상자가 책 전체에 몇 곳인지(템플릿 요소)
        let mut copies = 0;
        for p in 0..self.doc.pages().len() {
            let v = if p == page { None } else { Some(self.page_boxes(p)) };
            copies += v.as_ref().unwrap_or(&boxes).iter().filter(|x| src_of(x).is_some_and(|s| s.0 == file && s.1 == range)).count();
            if copies > 999 { break; }
        }
        // 미루어 안 상자는 지면에서 셀 수 없으므로, 그 템플릿 함수를 부른 곳의 수로 센다
        if inferred { copies = self.world.text_of(el.file).map(|t| edit::count_calls(&t, &el.name)).unwrap_or(1); }
        let local = {
            let site = if el.file == file { Some(text.clone()) } else { self.world.text_of(el.file) };
            site.is_some_and(|st| edit::box_can_local(&text, &range, Some((&st, el.range.start))))
        };
        Some(BoxSel { file, range, name, grid, page: bx.page, x: bx.x, y: bx.y, w: bx.w, h: bx.h, cols, bounds, rows, rbounds, copies: copies.max(1), local })
    }

    /// 원고 자리 `pos`를 품은 가장 가까운 상자·표: 요소 사슬을 안쪽부터 훑어 처음으로 상자가 잡히는 것.
    fn box_around(&self, file: FileId, pos: usize, at: (u32, f32, f32)) -> Option<ElemSel> {
        let text = self.world.text_of(file)?;
        for e in edit::elem_chain(&text, pos).into_iter().take(12) {
            let el = ElemSel { file, range: e.range, name: e.name, at, bx: None };
            if let Some(bx) = self.find_box(&el, None) { return Some(ElemSel { bx: Some(bx), ..el }); }
        }
        None
    }

    /// 손잡이를 보여 줄 상자를 다시 찾는다: 고른 요소에 제 상자가 있으면 그것으로 충분하고,
    /// 없으면 고른 요소나 커서를 품은 바깥 상자를 찾아 둔다.
    fn refresh_cbox(&mut self) {
        self.cbox = None;
        if let Some(el) = &self.elem {
            if el.bx.is_none() { self.cbox = self.box_around(el.file, el.range.start, el.at); }
        } else if let Some(c) = self.caret {
            if self.sel_range().is_none() {
                self.cbox = self.box_around(c.pos.file, c.pos.off, (c.page, c.x, c.y - c.size * 0.3));
            }
        }
    }

    fn box_json(&self, b: &BoxSel, own: bool) -> Value {
        json!({
            "page": b.page, "x": b.x, "y": b.y, "w": b.w, "h": b.h,
            "bounds": b.bounds, "cols": b.cols, "rbounds": b.rbounds, "rows": b.rows, "grid": b.grid, "name": b.name, "copies": b.copies,
            "file": b.file.vpath().get_without_slash(),
            "line": self.world.source_of(b.file).and_then(|s| s.lines().byte_to_line(b.range.start)).unwrap_or(0) + 1,
            "own": own, "local": b.local,
        })
    }

    /// 템플릿 함수 `name`의 본문이 곧 상자 하나라면 그 부름의 원고 자리(교재의 원고 파일들에서 찾는다).
    fn fn_body(&self, name: &str) -> Option<(FileId, std::ops::Range<usize>)> {
        let ids: Vec<FileId> = self.world.files.lock().unwrap().iter()
            .filter(|(_, e)| e.as_ref().is_ok_and(|e| e.in_project && e.source.is_some())).map(|(id, _)| *id).collect();
        ids.into_iter().find_map(|id| self.world.text_of(id).and_then(|t| edit::fn_sized_body(&t, name)).map(|r| (id, r)))
    }

    fn refresh_box(&mut self, near: Option<(FileId, std::ops::Range<usize>, f32, f32)>) {
        let Some(el) = self.elem.take() else { return };
        let bx = self.find_box(&el, near);
        self.elem = Some(ElemSel { bx, ..el });
    }

    /// 상자의 오른쪽 가장자리(`col` 없음)나 칸 사이 경계(`col`번째 칸 뒤)를 `dx`pt 만큼 끈다.
    /// 고른 요소에 제 상자가 없으면(또는 고른 요소 없이 커서만 있으면) 둘러싼 상자를 고친다.
    /// 템플릿 함수가 그린 상자는 이 곳만 바꾸고, `all`이면 그 템플릿이 쓰인 모든 곳을 바꾼다.
    /// `vert`: 높이를 바꾼다(`col`은 줄 번호, `dx`는 아래로 끈 양).
    fn elem_resize(&mut self, vert: bool, col: Option<usize>, dx: f32, all: bool) {
        let around = !self.elem.as_ref().is_some_and(|e| e.bx.is_some());
        let Some(mut el) = (if around { self.cbox.take() } else { self.elem.take() }) else {
            self.msg = Some(("이 요소는 지면에서 너비를 바꿀 수 없습니다.".into(), "warn"));
            return;
        };
        let mut done = false;
        if let Some(bx) = el.bx.take() {
            let before = self.world.text_of(bx.file).unwrap_or_default();
            let same = el.file == bx.file;
            let site_text = if same { before.clone() } else { self.world.text_of(el.file).unwrap_or_default() };
            let (vert, dx) = if vert && bx.name == "image" && bx.h > 0.5 && !edit::has_named(&before, &bx.range, "height") { (false, dx * bx.w / bx.h) } else { (vert, dx) };
            match edit::box_resize(&before, &bx.range, Some((&site_text, el.range.start)), !all && bx.copies > 1, vert, col, dx, Some(if vert { bx.h } else { bx.w }), if vert { &bx.rows } else { &bx.cols }) {
                Ok(be) => {
                    // 상자가 적힌 파일과 부른 자리의 파일이 같으면 한 번에 고친다
                    let (de, se): (Vec<edit::Edit>, Vec<edit::Edit>) = if same { (be.def.iter().chain(be.site.iter()).cloned().collect(), vec![]) } else { (be.def.clone(), be.site.clone()) };
                    let ok = match (de.is_empty(), se.is_empty()) {
                        (false, true) => self.apply_file(bx.file, edit::apply_edits(&before, &de)),
                        (true, false) => self.apply_file(el.file, edit::apply_edits(&site_text, &se)),
                        (false, false) => self.apply_two(bx.file, edit::apply_edits(&before, &de), el.file, edit::apply_edits(&site_text, &se)),
                        (true, true) => false,
                    };
                    if ok {
                        let range = edit::map_pos(&de, bx.range.start)..edit::map_pos(&de, bx.range.end);
                        let ee = if same { &de } else { &se };
                        el.range = edit::map_pos(ee, el.range.start)..edit::map_pos(ee, el.range.end);
                        // 커서의 원고 자리도 고친 만큼 민다
                        let shift = |p: Pos| -> Pos {
                            if p.file == bx.file { Pos { file: p.file, off: edit::map_pos(&de, p.off) } }
                            else if p.file == el.file { Pos { file: p.file, off: edit::map_pos(&se, p.off) } } else { p }
                        };
                        if let Some(c) = self.caret {
                            let hint = self.hint();
                            self.caret = Some(self.locate(shift(c.pos), c.aff_end, hint));
                        }
                        if let Some(a) = self.anchor { self.anchor = Some(shift(a)); }
                        el.bx = self.find_box(&el, Some((bx.file, range, bx.x, bx.y))).or_else(|| self.find_box(&el, None));
                        if bx.copies > 1 {
                            let n = bx.copies;
                            self.msg = Some(if be.local {
                                (crate::lang::f("이 상자만 바꿨습니다. 같은 템플릿의 {0}곳을 모두 바꾸려면 Shift를 누른 채 끄세요.", &[&n]), "info")
                            } else {
                                (crate::lang::f("같은 템플릿의 상자 {0}곳을 함께 바꿨습니다. 되돌리려면 Ctrl+Z를 누르세요.", &[&n]), "info")
                            });
                        }
                        done = true;
                    } else { el.bx = Some(bx); }
                }
                Err(e) => { self.msg = Some((e, "warn")); el.bx = Some(bx); }
            }
        }
        if around { self.cbox = Some(el); } else { self.elem = Some(el); }
        if done && around && self.cbox.as_ref().is_some_and(|e| e.bx.is_none()) { self.refresh_cbox(); }
    }

    fn hit_any(&self, page: usize, x: f32, y: f32) -> Option<(usize, bool)> {
        let &(a, b) = self.ix.page_ranges.get(page)?;
        let mut best: Option<(usize, f32)> = None;
        for gi in a..b {
            let g = &self.ix.glyphs[gi];
            let (top, bot) = (g.y - g.size * 0.92, g.y + g.size * 0.36);
            let dy = if y < top { top - y } else if y > bot { y - bot } else { 0.0 };
            let dx = if x < g.x0 { g.x0 - x } else if x > g.x1 { x - g.x1 } else { 0.0 };
            let sc = dy * 6.0 + dx;
            if sc < 60.0 && best.map_or(true, |b| sc < b.1) { best = Some((gi, sc)); }
        }
        best.map(|(gi, sc)| (gi, sc == 0.0))
    }

    fn elem_grow(&mut self) {
        let Some(el) = &self.elem else { return };
        let text = self.world.text_of(el.file).unwrap_or_default();
        let chain = edit::elem_chain(&text, el.range.start);
        let next = chain.into_iter().find(|e| e.range.start <= el.range.start && e.range.end >= el.range.end && e.range != el.range);
        match next {
            Some(e) => {
                let (file, at) = (el.file, el.at);
                self.elem = Some(ElemSel { file, range: e.range, name: e.name, at, bx: None });
                self.refresh_box(None);
            }
            None => self.msg = Some(("더 넓힐 수 없습니다.".into(), "info")),
        }
    }

    fn apply_file(&mut self, file: FileId, new_text: String) -> bool {
        let Some(before) = self.world.text_of(file) else { return false };
        let w = Work::new(new_text, 0, 0);
        if !self.commit(file, &before, &w) { return false; }
        self.push_undo(Step { file, before, after: w.text, caret_before: None, caret_after: None, kind: 0, time: Instant::now() });
        true
    }

    /// 두 파일을 함께 고친다(템플릿 파일과 본문 파일). 되돌리기는 한 번에 둘 다 되돌린다.
    fn apply_two(&mut self, f1: FileId, t1: String, f2: FileId, t2: String) -> bool {
        let (Some(b1), Some(b2)) = (self.world.text_of(f1), self.world.text_of(f2)) else { return false };
        self.set_text(f1, &t1);
        self.set_text(f2, &t2);
        if let Err(e) = self.compile() {
            self.set_text(f1, &b1);
            self.set_text(f2, &b2);
            self.msg = Some((format!("이 수정은 조판 오류가 나서 적용하지 않았습니다. ({e})"), "error"));
            return false;
        }
        self.push_undo(Step { file: f1, before: b1, after: t1, caret_before: None, caret_after: None, kind: 0, time: Instant::now() });
        self.undo.push(Step { file: f2, before: b2, after: t2, caret_before: None, caret_after: None, kind: LINKED, time: Instant::now() });
        true
    }

    fn elem_delete(&mut self) {
        let Some(el) = self.elem.take() else { return };
        let text = self.world.text_of(el.file).unwrap_or_default();
        match edit::elem_delete(&text, &el.range) {
            Ok(t) => { if !self.apply_file(el.file, t) { self.elem = Some(el); } }
            Err(e) => { self.msg = Some((e, "warn")); self.elem = Some(el); }
        }
    }

    fn elem_move(&mut self, dx: f32, dy: f32) {
        let Some(el) = self.elem.take() else { return };
        let text = self.world.text_of(el.file).unwrap_or_default();
        match edit::elem_move(&text, &el.range, dx, dy) {
            Ok((t, r)) => {
                if self.apply_file(el.file, t.clone()) {
                    let name = edit::elem_chain(&t, r.start).into_iter().find(|e| e.range == r).map(|e| e.name).unwrap_or(el.name.clone());
                    self.elem = Some(ElemSel { file: el.file, range: r, name, at: (el.at.0, el.at.1 + dx, el.at.2 + dy), bx: None });
                    self.refresh_box(None);
                } else { self.elem = Some(el); }
            }
            Err(e) => { self.msg = Some((e, "warn")); self.elem = Some(el); }
        }
    }

    fn elem_view(&self) -> Value {
        let Some(el) = &self.elem else { return Value::Null };
        let (a, b) = (el.range.start as u32, el.range.end as u32);
        let inside = |g: &G| g.file == Some(el.file) && g.s >= a && g.s < b;
        let n = self.ix.glyphs.len();
        let mut rects: Vec<Value> = vec![];
        let mut copies: std::collections::HashMap<u32, u32> = Default::default();
        let mut i = 0;
        while i < n {
            if !inside(&self.ix.glyphs[i]) { i += 1; continue; }
            // 한 덩어리: 사이에 낀(원고 자리를 모르는) 글자 몇 개는 건너뛴다
            let (mut j, mut last) = (i, i);
            while j < n && j - last <= 8 && self.ix.glyphs[j].page == self.ix.glyphs[i].page {
                if inside(&self.ix.glyphs[j]) { last = j; }
                j += 1;
            }
            // 같은 줄에서 바로 뒤따르는, 자리를 모르는 글자(세어 넣은 숫자 등)까지 품는다
            let mut end = last;
            while end + 1 < n && self.ix.glyphs[end + 1].line == self.ix.glyphs[last].line && self.ix.glyphs[end + 1].file.is_none() { end += 1; }
            let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
            for g in &self.ix.glyphs[i..=end] {
                x0 = x0.min(g.x0); x1 = x1.max(g.x1);
                y0 = y0.min(g.y - g.size * 0.92); y1 = y1.max(g.y + g.size * 0.3);
                if inside(g) && charlevel(g) && g.e > g.s { *copies.entry(g.s).or_default() += 1; }
            }
            rects.push(json!([self.ix.glyphs[i].page, x0 - 2.0, y0 - 2.0, x1 - x0 + 4.0, y1 - y0 + 4.0]));
            if rects.len() >= 400 { break; }
            i = end + 1;
        }
        let line = self.world.source_of(el.file).and_then(|s| s.lines().byte_to_line(el.range.start)).unwrap_or(0) + 1;
        let image = el.bx.as_ref().is_some_and(|b| b.name == "image");
        if image { if let Some(b) = &el.bx { rects = vec![json!([b.page, b.x, b.y, b.w, b.h])]; } }
        json!({
            "image": image,
            "rects": rects,
            "copies": copies.values().copied().max().unwrap_or(0),
            "name": el.name,
            "file": el.file.vpath().get_without_slash(),
            "line": line,
            "box": el.bx.as_ref().map(|b| self.box_json(b, b.file == el.file && b.range == el.range)),
        })
    }

    // ───────────── 고치기

    fn flush_comp(&mut self) {
        if let Some(cp) = self.comp.take() {
            if let Some(now) = self.world.text_of(cp.file) {
                if now != cp.base_text {
                    self.push_undo(Step { file: cp.file, before: cp.base_text, after: now, caret_before: cp.caret_before, caret_after: self.caret.map(|c| c.pos), kind: 0, time: Instant::now() });
                }
            }
        }
    }

    fn push_undo(&mut self, st: Step) {
        self.redo.clear();
        if st.kind != 0 {
            if let Some(last) = self.undo.last_mut() {
                if last.kind == st.kind && last.file == st.file && last.caret_after == st.caret_before && st.time.duration_since(last.time).as_millis() < 1500 {
                    last.after = st.after; last.caret_after = st.caret_after; last.time = st.time;
                    return;
                }
            }
        }
        self.undo.push(st);
        if self.undo.len() > 500 { self.undo.remove(0); }
    }

    fn work(&self) -> Option<(FileId, Work)> {
        let c = self.caret?;
        let text = self.world.text_of(c.pos.file)?;
        let anchor = match self.anchor { Some(a) if a.file == c.pos.file => a.off, _ => c.pos.off };
        Some((c.pos.file, Work::new(text, c.pos.off, anchor)))
    }

    /// 연산을 적용하고 다시 조판한다. 조판이 깨지면 되돌린다.
    fn apply(&mut self, kind: u8, aff_end: bool, f: impl FnOnce(&mut Work) -> edit::R<()>) -> bool {
        let Some((file, mut w)) = self.work() else {
            self.msg = Some(("먼저 고칠 자리를 눌러 커서를 놓아 주세요.".into(), "info"));
            return false;
        };
        let before = w.text.clone();
        let caret_before = self.caret.map(|c| c.pos);
        if let Err(e) = f(&mut w) { self.msg = Some((e, "warn")); return false; }
        if !self.commit(file, &before, &w) { return false; }
        let hint = self.hint();
        self.caret = Some(self.locate(Pos { file, off: w.caret }, aff_end, hint));
        self.anchor = if w.anchor != w.caret { Some(Pos { file, off: w.anchor }) } else { None };
        if w.text != before {
            self.push_undo(Step { file, before, after: w.text, caret_before, caret_after: self.caret.map(|c| c.pos), kind, time: Instant::now() });
        }
        if let Some(name) = &w.note { self.note_killed(name); }
        true
    }

    /// 원고 범위 [a, b)의 글자가 지면에 굵게 찍혔는지: (굵은 글자 수, 굵기를 알 수 있는 글자 수).
    fn bold_count(&self, file: FileId, a: usize, b: usize) -> (usize, usize) {
        let Some(v) = self.ix.by_file.get(&file) else { return (0, 0) };
        let from = v.partition_point(|&(s, _)| (s as usize) < a);
        let (mut nb, mut n) = (0, 0);
        for &(s, gi) in &v[from..] {
            if s as usize >= b { break; }
            match self.ix.glyphs[gi as usize].bold { 1 => { nb += 1; n += 1; } 0 => n += 1, _ => {} }
        }
        (nb, n)
    }

    /// 원고 범위 [a, b)의 글자에 지면에서 선(`bit`: 1 밑줄, 2 취소선)이 그어졌는지: (그어진 글자 수, 전체 글자 수).
    fn deco_count(&self, file: FileId, a: usize, b: usize, bit: u8) -> (usize, usize) {
        let Some(v) = self.ix.by_file.get(&file) else { return (0, 0) };
        let from = v.partition_point(|&(s, _)| (s as usize) < a);
        let (mut nd, mut n) = (0, 0);
        for &(s, gi) in &v[from..] {
            if s as usize >= b { break; }
            let g = &self.ix.glyphs[gi as usize];
            if (g.x1 - g.x0).abs() < 0.05 { continue; }
            n += 1;
            if g.deco & bit != 0 { nd += 1; }
        }
        (nd, n)
    }

    /// 밑줄·취소선 켜고 끄기. 지면에 그어진 선을 따른다: `#underline[..]`이 아니라 문서의 규칙이나 템플릿이
    /// 그은 선(예: `#show emph: it => underline(..)`)이면, 그 선을 만든 글줄 꾸밈을 찾아 벗긴다.
    fn toggle_line(&mut self, st: Style) {
        let bit: u8 = if st == Style::Under { 1 } else { 2 };
        let drawn = self.work().and_then(|(file, w)| {
            let (a, b) = w.sel()?;
            let (nd, n) = self.deco_count(file, a, b, bit);
            Some(n > 0 && nd == n)
        }).unwrap_or(false);
        if !drawn {
            let u = self.under_fn.clone();
            self.apply(0, true, |w| edit::toggle(w, st, &u));
            return;
        }
        let Some((file, mut w)) = self.work() else { return };
        let before = w.text.clone();
        let caret_before = self.caret.map(|c| c.pos);
        let was_bold = w.sel().is_some_and(|(a, b)| { let (nb, n) = self.bold_count(file, a, b); n > 0 && nb == n });
        // 1) 원고의 밑줄·취소선 표식을 걷어 낸다
        if let Err(e) = edit::style_strip(&mut w, st) { self.msg = Some((e, "warn")); return; }
        let mut left = true;
        if w.text != before {
            if !self.commit(file, &before, &w) { return; }
            left = w.sel().is_some_and(|(a, b)| self.deco_count(file, a, b, bit).0 > 0);
        }
        // 2) 그래도 선이 남으면: 선택에 걸친 글줄 꾸밈을 안쪽부터 하나씩 벗겨 보고, 선이 사라지는 것을 고른다
        if left {
            let (a, b) = w.sel().unwrap_or((0, 0));
            let mut found = false;
            for key in edit::peel_kinds(&w.text, a, b) {
                let mut t = w.clone();
                if edit::peel(&mut t, &key).is_err() || t.text == w.text { continue; }
                if self.try_text(file, &t.text).is_err() { continue; }
                let gone = t.sel().is_some_and(|(a, b)| { let (nd, n) = self.deco_count(file, a, b, bit); n > 0 && nd == 0 });
                if gone { w = t; found = true; break; }
                let _ = self.try_text(file, &w.text);
            }
            if !found && w.text == before {
                self.msg = Some(("이 꾸밈은 템플릿이나 문서의 규칙이 준 것이라 지면에서 풀 수 없습니다.".into(), "warn"));
                return;
            }
            if found {
                let bold_now = |s: &Session, w: &Work| w.sel().map(|(a, b)| s.bold_count(file, a, b));
                if was_bold {
                    // 벗긴 꾸밈이 굵기도 주고 있었으면 굵기는 남긴다
                    if bold_now(self, &w).is_some_and(|(nb, n)| n > 0 && nb < n) {
                        let mut t = w.clone();
                        if edit::wrap_with(&mut t, "#text(weight: \"bold\")[").is_ok() && self.try_text(file, &t.text).is_ok() { w = t; }
                    }
                } else {
                    // 굵기를 풀려고 감쌌던 `#text(weight: "regular")[..]`가 이제 쓸모없으면 걷어 낸다
                    let mut t = w.clone();
                    if edit::bold_strip(&mut t, false).is_ok() && t.text != w.text && self.try_text(file, &t.text).is_ok() {
                        if bold_now(self, &t).is_some_and(|(nb, n)| n > 0 && nb == 0) { w = t; } else { let _ = self.try_text(file, &w.text); }
                    }
                }
            }
        }
        let hint = self.hint();
        self.caret = Some(self.locate(Pos { file, off: w.caret }, true, hint));
        self.anchor = if w.anchor != w.caret { Some(Pos { file, off: w.anchor }) } else { None };
        if w.text != before {
            self.push_undo(Step { file, before, after: w.text, caret_before, caret_after: self.caret.map(|c| c.pos), kind: 0, time: Instant::now() });
        }
    }

    /// 선택한 글(없으면 커서 곁의 글자)이 지면에 찍힌 크기와 색. 섞여 있으면 None.
    fn look(&self) -> (Option<f32>, Option<[u8; 3]>) {
        let Some(c) = self.caret else { return (None, None) };
        let Some((a, b)) = self.sel_range() else {
            return match c.gi.map(|gi| self.glyph(gi)) { Some(g) => (Some(g.size), Some(g.fill)), None => (None, None) };
        };
        let Some(v) = self.ix.by_file.get(&c.pos.file) else { return (None, None) };
        let from = v.partition_point(|&(s, _)| (s as usize) < a);
        let (mut size, mut fill, mut n) = (None, None, 0);
        let (mut one_size, mut one_fill) = (true, true);
        for &(s, gi) in &v[from..] {
            if s as usize >= b { break; }
            let g = &self.ix.glyphs[gi as usize];
            if (g.x1 - g.x0).abs() < 0.05 { continue; }
            if n == 0 { size = Some(g.size); fill = Some(g.fill); }
            if size.is_some_and(|x: f32| (x - g.size).abs() > 0.05) { one_size = false; }
            if fill != Some(g.fill) { one_fill = false; }
            n += 1;
        }
        (size.filter(|_| one_size), fill.filter(|_| one_fill))
    }

    /// 선택한 글의 글자 크기를 바꾼다: `delta`만큼 키우거나, `size`pt로.
    fn text_size(&mut self, delta: Option<f32>, size: Option<f32>) {
        // 지금 크기: 선택의 첫 글자
        let cur = self.caret.and_then(|c| {
            let (a, b) = self.sel_range()?;
            let v = self.ix.by_file.get(&c.pos.file)?;
            let from = v.partition_point(|&(s, _)| (s as usize) < a);
            v[from..].iter().take_while(|&&(s, _)| (s as usize) < b).map(|&(_, gi)| self.ix.glyphs[gi as usize].size).next()
        });
        let Some(cur) = cur else {
            self.msg = Some(("먼저 서식을 바꿀 글자를 끌어서 선택해 주세요.".into(), "warn"));
            return;
        };
        let new = size.unwrap_or(cur + delta.unwrap_or(0.0));
        let new = ((new * 2.0).round() / 2.0).clamp(2.0, 400.0);
        if (new - cur).abs() < 0.01 { return; }
        self.apply(0, true, |w| edit::text_size(w, cur, new));
    }

    /// 굵게 켜고 끄기. 원고의 표식만 보지 않고 지면에 실제로 찍힌 굵기를 따른다:
    /// `#text(weight: "bold")`나 템플릿·show 규칙이 굵게 만든 글자도 굵은 글자로 보고 푼다.
    fn toggle_bold(&mut self) {
        let Some((file, mut w)) = self.work() else {
            self.msg = Some(("먼저 고칠 자리를 눌러 커서를 놓아 주세요.".into(), "info"));
            return;
        };
        let before = w.text.clone();
        let caret_before = self.caret.map(|c| c.pos);
        let Some((a, b)) = w.sel() else {
            self.msg = Some(("먼저 서식을 바꿀 글자를 끌어서 선택해 주세요.".into(), "warn"));
            return;
        };
        let (nb, n) = self.bold_count(file, a, b);
        let on = edit::fmt_state(&w.text, a, b)[0] || (n > 0 && nb == n);
        // 1) 굵기를 만든 꾸밈을 원고에서 걷어 낸다
        if let Err(e) = edit::bold_strip(&mut w, on) { self.msg = Some((e, "warn")); return; }
        let mut more = w.text == before;
        if !more {
            if !self.commit(file, &before, &w) { return; }
            // 걷어 냈는데도 지면의 굵기가 그대로이면(바깥 꾸밈이나 템플릿이 준 굵기) 덧씌워야 한다
            if let Some((a, b)) = w.sel() {
                let (nb, n) = self.bold_count(file, a, b);
                more = if on { nb > 0 } else { n > 0 && nb < n };
            }
        }
        // 2) 덧씌운다: 끌 때는 `#text(weight: "regular")[..]`, 켤 때는 `*..*`
        if more {
            let mut w2 = w.clone();
            match edit::bold_wrap(&mut w2, on) {
                Ok(()) => {
                    let mid = w.text.clone();
                    if self.commit(file, &mid, &w2) { w = w2; } else if mid == before { return; }
                }
                Err(e) => if w.text == before { self.msg = Some((e, "warn")); return; },
            }
        }
        let hint = self.hint();
        self.caret = Some(self.locate(Pos { file, off: w.caret }, true, hint));
        self.anchor = if w.anchor != w.caret { Some(Pos { file, off: w.anchor }) } else { None };
        if w.text != before {
            self.push_undo(Step { file, before, after: w.text, caret_before, caret_after: self.caret.map(|c| c.pos), kind: 0, time: Instant::now() });
        }
    }

    fn note_killed(&mut self, name: &str) {
        self.msg = Some((crate::lang::f("#{0} 요소를 통째로 지웠습니다. 되돌리려면 Ctrl+Z를 누르세요.", &[&name]), "info"));
    }

    /// 파일 본문을 바꿔 조판해 본다. 조판이 깨지면 본문을 되돌리고 오류를 돌려준다
    /// (지면과 색인은 앞선 조판 그대로이므로 다시 조판할 필요가 없다).
    fn try_text(&mut self, file: FileId, text: &str) -> Result<(), String> {
        let Some(before) = self.world.text_of(file) else { return Err(String::new()) };
        if before == text { return Ok(()); }
        self.set_text(file, text);
        match self.compile() {
            Ok(()) => Ok(()),
            Err(e) => { self.set_text(file, &before); Err(e) }
        }
    }

    fn commit(&mut self, file: FileId, before: &str, w: &Work) -> bool {
        if w.text == before { return true; }
        if let Err(e) = self.try_text(file, &w.text) {
            self.msg = Some((format!("이 수정은 조판 오류가 나서 적용하지 않았습니다. ({e})"), "error"));
            return false;
        }
        true
    }

    /// 지면에서 옆 글로 커서를 옮긴다(글 상자의 가장자리처럼 더 지울 것이 없는 자리에서). 자리가 바뀌면 true.
    fn hop(&mut self, fwd: bool) -> bool {
        let Some(c) = self.caret else { return false };
        let Some(gi) = c.gi else { return false };
        let g = self.glyph(gi);
        let mut new: Option<Caret> = None;
        // 커서가 이 글자에서 떨어진 자리(요소 뒤 등)에 있었으면 먼저 이 글자 곁으로
        if editable(g) && g.file == Some(c.pos.file) {
            if !fwd && c.pos.off > g.e as usize { new = Some(self.caret_on(gi, g.e as usize)); }
            if fwd && c.pos.off < g.s as usize { new = Some(self.caret_on(gi, g.s as usize)); }
        }
        let mut i = gi;
        for _ in 0..6 {
            if new.is_some_and(|n| n.pos != c.pos) { break; }
            let Some(n) = self.next_editable(i, fwd) else { return false };
            let ng = self.glyph(n);
            new = Some(self.caret_on(n, if fwd { ng.s } else { ng.e } as usize));
            i = n;
        }
        match new {
            Some(n) if n.pos != c.pos => { self.caret = Some(n); self.anchor = None; true }
            _ => false,
        }
    }

    /// Backspace·Delete를 `n`번(낱말 단위 포함). 글줄에 낀 꾸밈은 그냥 넘어가며 지우고,
    /// 글 상자의 가장자리에 닿으면 커서를 지면의 옆 글로 옮겨, 누르고 있기만 해도 이어서 지워지게 한다.
    fn del_many(&mut self, fwd: bool, word: bool, n: usize) {
        let op = |w: &mut Work| -> edit::R<()> {
            w.edge = false; w.note = None;
            if word { edit::del_word(w, fwd) } else if fwd { edit::delete(w) } else { edit::backspace(w) }
        };
        let mut left = n.clamp(1, 80);
        let mut killed: Option<String> = None;
        let mut free = 0;
        while left > 0 {
            let Some((file, w0)) = self.work() else {
                self.msg = Some(("먼저 고칠 자리를 눌러 커서를 놓아 주세요.".into(), "info"));
                return;
            };
            let caret_before = self.caret.map(|c| c.pos);
            // 1) 조판 없이 이어서 지울 수 있는 데까지 지운다
            let mut trail: Vec<Work> = vec![];
            let (mut edge, mut err) = (false, None::<String>);
            while trail.len() < left {
                let prev = trail.last().unwrap_or(&w0);
                let mut t = prev.clone();
                match op(&mut t) {
                    Err(e) => { err = Some(e); break; }
                    Ok(()) if t.edge || t.text == prev.text => { edge = true; break; }
                    Ok(()) => trail.push(t),
                }
            }
            // 2) 조판한다. 깨지면: 한두 걸음 더 지워 보고(빈 껍데기가 조판을 깨는 경우), 그래도 안 되면 한 걸음씩
            let l0 = trail.len();
            let mut ok_len = 0;
            let mut fail: Option<String> = None;
            if l0 > 0 {
                let mut cands = vec![l0, l0 + 1, l0 + 2];
                if l0 > 1 { cands.extend([1, 2, 3]); }
                let mut tried: Vec<usize> = vec![];
                for k in cands {
                    if tried.contains(&k) { continue; }
                    tried.push(k);
                    while trail.len() < k {
                        let prev = trail.last().unwrap();
                        let mut t = prev.clone();
                        match op(&mut t) {
                            Ok(()) if !t.edge && t.text != prev.text => trail.push(t),
                            _ => break,
                        }
                    }
                    if trail.len() < k { continue; }
                    match self.try_text(file, &trail[k - 1].text) {
                        Ok(()) => { ok_len = k; break; }
                        Err(e) => { fail.get_or_insert(e); }
                    }
                }
                if ok_len == 0 {
                    // 어떻게 지워도 조판이 깨지는 글자: 알리고 건너뛴다
                    self.msg = Some((format!("이 글자는 지우면 조판 오류가 나서 건너뛰었습니다. ({})", fail.unwrap_or_default()), "error"));
                    self.hop(fwd);
                    return;
                }
                let w = trail[ok_len - 1].clone();
                for t in &trail[..ok_len] { if let Some(nm) = &t.note { killed = Some(nm.clone()); } }
                let hint = self.hint();
                self.caret = Some(self.locate(Pos { file, off: w.caret }, !fwd, hint));
                self.anchor = None;
                self.push_undo(Step { file, before: w0.text, after: w.text, caret_before, caret_after: self.caret.map(|c| c.pos), kind: 2, time: Instant::now() });
                left = left.saturating_sub(ok_len.min(l0).max(1));
                if ok_len < l0 { continue; }
            }
            if let Some(e) = err { self.msg = Some((e, "warn")); return; }
            if edge {
                let spot = |c: Option<Caret>| c.map(|c| (c.page, c.x, c.y));
                let from = spot(self.caret);
                if !self.hop(fwd) { break; }
                // 보이는 자리가 그대로면(빈 글 상자에서 바로 곁의 글자로) 이 누름으로 이어서 지운다
                let same = matches!((from, spot(self.caret)), (Some(a), Some(b)) if a.0 == b.0 && (a.1 - b.1).abs() < 0.5 && (a.2 - b.2).abs() < 0.5);
                if same && free < 3 { free += 1; } else { left = left.saturating_sub(1); }
            } else if l0 == 0 { break; }
        }
        if let Some(name) = killed { self.note_killed(&name); }
    }

    fn compose(&mut self, text: &str, end: bool) {
        if self.comp.is_none() {
            let Some((file, w)) = self.work() else { return };
            self.comp = Some(Comp { file, base_text: w.text, base_caret: w.caret, base_anchor: w.anchor, caret_before: self.caret.map(|c| c.pos) });
        }
        let cp = self.comp.as_ref().unwrap();
        let file = cp.file;
        let mut w = Work::new(cp.base_text.clone(), cp.base_caret, cp.base_anchor);
        let cur = self.world.text_of(file).unwrap_or_default();
        let ok = match edit::insert(&mut w, text) {
            Ok(()) => self.commit(file, &cur, &w),
            Err(e) => { self.msg = Some((e, "warn")); false }
        };
        if ok {
            let hint = self.hint();
            self.caret = Some(self.locate(Pos { file, off: w.caret }, true, hint));
            self.anchor = None;
        }
        if end || !ok { self.flush_comp(); }
    }

    fn tab_width(&self) -> f32 {
        let Some(c) = self.caret else { return 20.0 };
        let stop = (c.size * 2.0).max(8.0);
        let left = c.gi.map(|gi| { let (a, b) = self.line_span(gi); (a..=b).map(|i| self.glyph(i).x0).fold(f32::MAX, f32::min) }).unwrap_or(c.x);
        let rel = (c.x - left).max(0.0);
        let mut w = stop - rel % stop;
        if w < c.size * 0.3 { w += stop; }
        w
    }

    fn undo_redo(&mut self, undo: bool) {
        let mut pos = None;
        let mut any = false;
        loop {
            let st = if undo { self.undo.pop() } else { self.redo.pop() };
            let Some(st) = st else { break };
            any = true;
            let (text, p) = if undo { (&st.before, st.caret_before) } else { (&st.after, st.caret_after) };
            self.set_text(st.file, text);
            pos = p;
            let kind = st.kind;
            if undo { self.redo.push(st); } else { self.undo.push(st); }
            // 두 파일을 함께 고친 걸음은 함께 되돌린다
            let more = if undo { kind == LINKED } else { self.redo.last().is_some_and(|n| n.kind == LINKED) };
            if !more { break; }
        }
        if !any { return; }
        if let Err(e) = self.compile() { self.msg = Some((format!("되돌리는 중 조판 오류: {e}"), "error")); }
        let hint = self.hint();
        self.caret = pos.map(|p| self.locate(p, true, hint));
        self.anchor = None;
    }

    pub fn save(&mut self) -> bool {
        self.flush_comp();
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
        let name: String = self.title.chars().map(|c| if r#"\/:*?"<>|"#.contains(c) { '_' } else { c }).collect();
        let dir = crate::data_dir().join("backup").join(name).join(stamp);
        match self.world.save_all(&dir) {
            Ok(names) if names.is_empty() => { self.msg = Some(("바뀐 내용이 없습니다.".into(), "info")); true }
            Ok(names) => { self.msg = Some((format!("저장했습니다: {}", names.join(", ")), "info")); true }
            Err(e) => { self.msg = Some((e, "error")); false }
        }
    }

    pub fn act(&mut self, req: &Value) {
        let t0 = Instant::now();
        self.act_inner(req);
        self.last_ms = t0.elapsed().as_millis() as u64;
    }

    fn act_inner(&mut self, req: &Value) {
        self.msg = None;
        let op = req["op"].as_str().unwrap_or("");
        if !matches!(op, "compose" | "composeEnd") { self.flush_comp(); }
        if op != "click" && op != "move" { self.lock = None; self.goal_x = None; }
        if !op.starts_with("elem") && !matches!(op, "pick" | "save" | "click" | "imageReplace") { self.elem = None; }
        let text = req["text"].as_str().unwrap_or("");
        if op != "elemResize" { self.cbox = None; }
        if !op.starts_with("math") { self.math = None; }
        self.act_op(op, text, req);
        if matches!(op, "click" | "pick" | "elemGrow" | "elemMove") { self.refresh_cbox(); }
    }

    fn act_op(&mut self, op: &str, text: &str, req: &Value) {
        match op {
            "click" => {
                let (page, x, y) = (req["page"].as_u64().unwrap_or(0) as usize, req["x"].as_f64().unwrap_or(0.0) as f32, req["y"].as_f64().unwrap_or(0.0) as f32);
                let extend = req["extend"].as_bool().unwrap_or(false);
                // 그림 위를 누르면 그림을 고른다
                if !extend && self.pick_image(page, x, y) { return; }
                self.elem = None;
                if !extend && self.empty_cell_click(page, x, y) { return; }
                self.click(page, x, y, extend, req["dbl"].as_bool().unwrap_or(false), req["tpl"].as_bool().unwrap_or(false));
            }
            "insertParts" => self.insert_parts(req["parts"].as_array().cloned().unwrap_or_default()),
            "mathSet" => self.math_set(req["body"].as_str().unwrap_or(""), req["block"].as_bool().unwrap_or(false)),
            "mathNew" => self.math_new(),
            "mathDelete" => self.math_delete(),
            "mathCancel" => self.math_cancel(),
            "mathDone" => self.math_done(),
            "imageReplace" => self.image_replace(req["path"].as_str().unwrap_or("")),
            "tableOp" => {
                let kind = req["kind"].as_str().unwrap_or("").to_string();
                self.apply(0, false, |w| { let (t, p) = edit::table_op(&w.text, w.caret, &kind)?; w.text = t; w.caret = p; w.anchor = p; Ok(()) });
            }
            "move" => self.mv(req["dir"].as_str().unwrap_or(""), req["shift"].as_bool().unwrap_or(false)),
            "insert" => {
                let typing = !text.chars().any(|c| c.is_whitespace()) && self.sel_range().is_none();
                self.apply(typing as u8, true, |w| edit::insert(w, text));
            }
            "compose" => self.compose(text, false),
            "composeEnd" => self.compose(text, true),
            "backspace" | "delete" | "wordBack" | "wordDel" => {
                let n = req["n"].as_u64().unwrap_or(1) as usize;
                self.del_many(matches!(op, "delete" | "wordDel"), matches!(op, "wordBack" | "wordDel"), n);
            }
            "enter" => { self.apply(0, false, edit::enter); }
            "linebreak" => { self.apply(0, false, edit::linebreak); }
            "tab" => { let wd = self.tab_width(); self.apply(0, true, |w| edit::tab(w, wd)); }
            "bold" => self.toggle_bold(),
            "textSize" => self.text_size(req["delta"].as_f64().map(|x| x as f32), req["size"].as_f64().map(|x| x as f32)),
            "textColor" => {
                let hex = req["color"].as_str().filter(|h| h.len() == 7 && h.starts_with('#') && h[1..].chars().all(|c| c.is_ascii_hexdigit())).map(|h| h.to_lowercase());
                self.apply(0, true, |w| edit::text_fill(w, hex.as_deref()));
            }
            "underline" => self.toggle_line(Style::Under),
            "strike" => self.toggle_line(Style::Strike),
            "italic" => {
                let st = match op { "italic" => Style::Italic, "underline" => Style::Under, _ => Style::Strike };
                let u = self.under_fn.clone();
                self.apply(0, true, |w| edit::toggle(w, st, &u));
            }
            "indent" => { self.apply(0, true, |w| edit::hanging(w, 1)); }
            "outdent" => { self.apply(0, true, |w| edit::hanging(w, -1)); }
            "align" => {
                let how = req["how"].as_str().filter(|h| ["left", "center", "right"].contains(h)).map(|h| h.to_string());
                self.apply(0, true, |w| edit::align(w, how.as_deref()));
            }
            "selectAll" => self.select_all(),
            "findSel" | "replace" | "replaceAll" => {
                let q = req["q"].as_str().unwrap_or("");
                let case = req["case"].as_bool().unwrap_or(false);
                let i = req["i"].as_u64().unwrap_or(0) as usize;
                let with = req["with"].as_str().unwrap_or("");
                match op {
                    "findSel" => { self.find_select(q, case, i); }
                    "replace" => self.replace_one(q, case, i, with),
                    _ => self.replace_all(q, case, with),
                }
            }
            "undo" => self.undo_redo(true),
            "redo" => self.undo_redo(false),
            "save" => { self.save(); }
            "pick" => {
                let (page, x, y) = (req["page"].as_u64().unwrap_or(0) as usize, req["x"].as_f64().unwrap_or(0.0) as f32, req["y"].as_f64().unwrap_or(0.0) as f32);
                if !self.pick_image(page, x, y) { self.pick(page, x, y); }
            }
            "elemGrow" => self.elem_grow(),
            "elemDelete" => self.elem_delete(),
            "elemMove" => self.elem_move(req["dx"].as_f64().unwrap_or(0.0) as f32, req["dy"].as_f64().unwrap_or(0.0) as f32),
            "elemResize" => match req["dy"].as_f64() {
                Some(dy) => self.elem_resize(true, req["row"].as_u64().map(|c| c as usize), dy as f32, req["all"].as_bool().unwrap_or(false)),
                None => self.elem_resize(false, req["col"].as_u64().map(|c| c as usize), req["dx"].as_f64().unwrap_or(0.0) as f32, req["all"].as_bool().unwrap_or(false)),
            },
            "elemClear" => { self.elem = None; }
            "pageDelete" => self.page_delete(req["page"].as_u64().unwrap_or(u64::MAX) as usize),
            _ => {}
        }
    }

    // ───────────── 쪽 지우기

    /// 쪽 `page`에만 찍힌 원고 조각들: (글자들, 그림들) 각각 (파일, 시작, 끝), 지면 순서.
    /// 여러 쪽에 찍힌 글자(머리말·쪽 번호·차례 등)와 템플릿의 정의·설정 안에서 온 것은 뺀다.
    fn own_spans(&self, page: usize, seen: &HashMap<(FileId, u32, u32), (u32, bool)>,
                 frames: &mut HashMap<FileId, Vec<std::ops::Range<usize>>>) -> (Vec<(FileId, usize, usize)>, Vec<(FileId, usize, usize)>) {
        let Some(&(g0, g1)) = self.ix.page_ranges.get(page) else { return (vec![], vec![]) };
        let mut gl = vec![];
        for g in &self.ix.glyphs[g0..g1] {
            let Some(f) = g.file else { continue };
            if g.e <= g.s || g.kind == K_NONE || seen.get(&(f, g.s, g.e)).is_none_or(|v| v.1) { continue; }
            gl.push((f, g.s as usize, g.e as usize));
        }
        let mut im = vec![];
        for b in self.page_boxes(page) {
            if let (true, Some((f, r))) = (b.img, b.shape) { im.push((f, r.start, r.end)); }
        }
        let mut keep = |v: &mut Vec<(FileId, usize, usize)>| v.retain(|&(f, s, e)| {
            if !self.world.in_project(f) { return false; }
            let fr = frames.entry(f).or_insert_with(|| self.world.text_of(f).map(|t| edit::frame_ranges(&t)).unwrap_or_default());
            !fr.iter().any(|r| r.start <= s && e <= r.end)
        });
        keep(&mut gl);
        keep(&mut im);
        (gl, im)
    }

    /// 지면의 한 쪽을 지운다: 그 쪽에 찍힌 원고 구간을 지운다. 설정·정의·불러오기는 남기고,
    /// 앞뒤 쪽에 걸친 문단·상자는 이 쪽에 든 부분만 지운다(틀은 남긴다). 빈 쪽이면 그 쪽을 만든 쪽 나누기를 지운다.
    fn page_delete(&mut self, page: usize) {
        self.flush_comp();
        let npages = self.ix.page_ranges.len();
        if page >= npages { return; }
        self.math = None; self.elem = None; self.lock = None;
        // 원고 조각마다 처음 찍힌 쪽과, 여러 쪽에 찍혔는지
        let mut seen: HashMap<(FileId, u32, u32), (u32, bool)> = HashMap::new();
        for g in &self.ix.glyphs {
            let Some(f) = g.file else { continue };
            if g.e <= g.s || g.kind == K_NONE { continue; }
            seen.entry((f, g.s, g.e)).and_modify(|v| if v.0 != g.page { v.1 = true; }).or_insert((g.page, false));
        }
        let mut frames = HashMap::new();
        let (gl, im) = self.own_spans(page, &seen, &mut frames);
        if gl.is_empty() && im.is_empty() { self.blank_page_delete(page, &seen, &mut frames); return; }
        let (g0, g1) = self.ix.page_ranges[page];
        // 파일마다 이 쪽에 든 구간
        let mut by: Vec<(FileId, usize, usize)> = vec![];
        for &(f, s, e) in gl.iter().chain(&im) {
            match by.iter_mut().find(|x| x.0 == f) { Some(x) => { x.1 = x.1.min(s); x.2 = x.2.max(e); } None => by.push((f, s, e)) }
        }
        let mut plan: Vec<(FileId, String, String, usize)> = vec![];
        for (f, mut a, mut b) in by {
            let Some(text) = self.world.text_of(f) else { continue };
            let fr = frames.get(&f).cloned().unwrap_or_default();
            let in_fr = |s: usize, e: usize| fr.iter().any(|r| r.start <= s && e <= r.end);
            // 다른 쪽에만 찍힌 글자로 경계를 잡는다: 그 앞(prev)·뒤(next)를 넘지 않는다
            let (mut prev, mut next, mut mixed) = (0usize, text.len(), false);
            for (&(gf, s, e), &(pg, multi)) in &seen {
                if gf != f || multi || pg as usize == page { continue; }
                let (s, e) = (s as usize, e as usize);
                if in_fr(s, e) { continue; }
                if e <= a { prev = prev.max(e); } else if s >= b { next = next.min(s); } else { mixed = true; }
            }
            if mixed {
                self.msg = Some(("이 쪽의 원고 사이에 다른 쪽에 찍힌 글이 섞여 있어 쪽을 지울 수 없습니다.".into(), "warn"));
                return;
            }
            // 다른 쪽에도 되풀이되는 글자(차례에 함께 찍힌 제목 등)도 이 쪽의 경계 안이면 함께 지운다
            for g in &self.ix.glyphs[g0..g1] {
                if g.file != Some(f) || g.e <= g.s { continue; }
                let (s, e) = (g.s as usize, g.e as usize);
                if in_fr(s, e) { continue; }
                if s >= prev && s < a { a = s; }
                if e <= next && e > b { b = e; }
            }
            // 이 쪽 안에 다 드는 덩어리(함수 부름·글 상자 등)에 일부만 걸쳤으면 통째로
            (a, b) = edit::widen_to_nodes(&text, a, b, prev, next);
            // 줄 단위로 넓힌다(다른 쪽의 글이 같은 줄에 없을 때)
            let ls = text[..a].rfind('\n').map(|i| i + 1).unwrap_or(0);
            if ls >= prev { a = ls; }
            let le = text[b..].find('\n').map(|i| b + i + 1).unwrap_or(text.len());
            if le <= next { b = le; }
            (a, b) = edit::widen_to_nodes(&text, a, b, prev, next);
            // 이 쪽을 끝맺는 쪽 나누기도 지운다. 마지막 쪽이면 이 쪽을 연 쪽 나누기를 지운다.
            let pbs = edit::pagebreaks(&text);
            if let Some(pb) = pbs.iter().find(|r| r.start >= b && r.end <= next && text[b..r.start].trim().is_empty()) {
                b = edit::whole_line(&text, pb.clone()).end.min(next).max(pb.end);
            } else if page + 1 == npages {
                if let Some(pb) = pbs.iter().rev().find(|r| r.end <= a && r.start >= prev && text[r.end..a].trim().is_empty()) {
                    a = edit::whole_line(&text, pb.clone()).start.max(prev).min(pb.start);
                }
            }
            let mut w = Work::new(text.clone(), b, a);
            if let Err(e) = edit::delete_sel(&mut w) { self.msg = Some((e, "warn")); return; }
            if w.text != text { plan.push((f, text, w.text, w.caret)); }
        }
        if plan.is_empty() { self.msg = Some(("이 쪽에는 지울 수 있는 원고가 없습니다.".into(), "info")); return; }
        let caret_before = self.caret.map(|c| c.pos);
        for p in &plan { self.set_text(p.0, &p.2); }
        if let Err(e) = self.compile() {
            for p in &plan { self.set_text(p.0, &p.1); }
            self.msg = Some((format!("이 수정은 조판 오류가 나서 적용하지 않았습니다. ({e})"), "error"));
            return;
        }
        let at = Pos { file: plan[0].0, off: plan[0].3 };
        for (i, (f, before, after, _)) in plan.into_iter().enumerate() {
            let st = Step { file: f, before, after, caret_before, caret_after: Some(at), kind: if i == 0 { 0 } else { LINKED }, time: Instant::now() };
            if i == 0 { self.push_undo(st); } else { self.undo.push(st); }
        }
        self.caret = Some(self.locate(at, false, None));
        self.anchor = None;
        self.msg = Some((crate::lang::f("{0}쪽을 지웠습니다. 되돌리려면 Ctrl+Z를 누르세요.", &[&(page + 1)]), "info"));
    }

    /// 지울 원고가 없는 빈 쪽: 앞뒤 쪽의 원고 사이에 적힌 쪽 나누기를 하나 지운다.
    fn blank_page_delete(&mut self, page: usize, seen: &HashMap<(FileId, u32, u32), (u32, bool)>,
                         frames: &mut HashMap<FileId, Vec<std::ops::Range<usize>>>) {
        let mut before: Option<(FileId, usize)> = None;
        for p in (0..page).rev() {
            if let Some(&(f, _, e)) = self.own_spans(p, seen, frames).0.last() { before = Some((f, e)); break; }
        }
        let mut after: Option<(FileId, usize)> = None;
        for p in page + 1..self.ix.page_ranges.len() {
            if let Some(&(f, s, _)) = self.own_spans(p, seen, frames).0.first() { after = Some((f, s)); break; }
        }
        let found = match (before, after) {
            (Some((f, e)), Some((g, s))) if f == g && e <= s => Some((f, e, s)),
            (Some((f, e)), None) => self.world.text_of(f).map(|t| (f, e, t.len())),
            (None, Some((g, s))) => Some((g, 0, s)),
            _ => None,
        };
        let hit = found.and_then(|(f, a, b)| {
            let text = self.world.text_of(f)?;
            let pb = edit::pagebreaks(&text).into_iter().find(|r| r.start >= a && r.end <= b)?;
            Some((f, text, pb))
        });
        let Some((f, text, pb)) = hit else {
            self.msg = Some(("이 빈 쪽을 만든 쪽 나누기를 원고에서 찾지 못했습니다(템플릿이 만든 빈 쪽일 수 있습니다).".into(), "warn"));
            return;
        };
        let r = edit::whole_line(&text, pb);
        let mut t = text.clone();
        t.replace_range(r.clone(), "");
        if self.apply_file(f, t) {
            self.caret = Some(self.locate(Pos { file: f, off: r.start }, false, None));
            self.anchor = None;
            self.msg = Some((crate::lang::f("{0}쪽(빈 쪽)을 만든 쪽 나누기를 지웠습니다. 되돌리려면 Ctrl+Z를 누르세요.", &[&(page + 1)]), "info"));
        }
    }

    // ───────────── 수식

    /// 글과 수식이 섞인 붙여넣기(LaTeX 수식을 화면에서 Typst로 바꾼 것): 한 걸음으로 넣는다.
    /// parts: [{"text": ".."} 또는 {"math": "Typst 수식 안쪽", "block": bool}]
    fn insert_parts(&mut self, parts: Vec<Value>) {
        let n = parts.iter().filter(|p| p["math"].is_string()).count();
        let ok = self.apply(0, true, |w| {
            for p in &parts {
                if let Some(t) = p["text"].as_str() {
                    edit::insert(w, t)?;
                } else if let Some(m) = p["math"].as_str() {
                    let src = edit::math_build(None, m, p["block"].as_bool().unwrap_or(false));
                    edit::math_insert_opt(w, &src, false)?;
                }
            }
            Ok(())
        });
        if ok && n > 0 && self.msg.is_none() {
            self.msg = Some((crate::lang::f("LaTeX 수식 {0}개를 Typst 수식으로 바꿔 넣었습니다. 되돌리려면 Ctrl+Z를 누르세요.", &[&n]), "info"));
        }
    }

    fn math_open(&mut self, file: FileId, r: std::ops::Range<usize>, spot: (u32, f32, f32, f32)) {
        self.flush_comp();
        let Some(base) = self.world.text_of(file) else { return };
        let caret_before = self.caret.map(|c| c.pos);
        self.caret = None; self.anchor = None; self.lock = None;
        self.math = Some(MathSel { file, range: Some(r), base, stepped: false, spot, caret_before, err: None });
    }

    /// 커서 자리에 새 수식을 넣을 준비: 원고에는 첫 글자를 칠 때 넣는다.
    fn math_new(&mut self) {
        self.flush_comp();
        let Some(c) = self.caret else {
            self.msg = Some(("먼저 수식을 넣을 자리를 눌러 커서를 놓아 주세요.".into(), "info"));
            return;
        };
        let Some(base) = self.world.text_of(c.pos.file) else { return };
        // 글을 선택해 두었으면 그 앞에 넣는다(선택한 글은 그대로 둔다)
        let off = self.sel_range().map(|(a, _)| a).unwrap_or(c.pos.off);
        self.anchor = None;
        self.math = Some(MathSel { file: c.pos.file, range: None, base, stepped: false, spot: (c.page, c.x, c.y, c.size), caret_before: Some(Pos { file: c.pos.file, off }), err: None });
        self.caret = None;
    }

    /// 고친 본문을 조판해 보고, 되면 되돌리기 걸음(수식 하나에 한 걸음)을 갱신한다.
    fn math_commit(&mut self, text: String) -> bool {
        let Some(m) = self.math.as_ref() else { return false };
        let file = m.file;
        if let Err(e) = self.try_text(file, &text) {
            if let Some(m) = self.math.as_mut() { m.err = Some(if e.is_empty() { "조판 오류".into() } else { e }); }
            return false;
        }
        let m = self.math.as_mut().unwrap();
        m.err = None;
        let after_pos = m.range.as_ref().map(|r| Pos { file, off: r.end });
        if m.stepped {
            if let Some(last) = self.undo.last_mut() { last.after = text; last.caret_after = after_pos; last.time = Instant::now(); }
        } else {
            m.stepped = true;
            let st = Step { file, before: m.base.clone(), after: text, caret_before: m.caret_before, caret_after: after_pos, kind: 0, time: Instant::now() };
            self.push_undo(st);
        }
        true
    }

    fn math_set(&mut self, body: &str, block: bool) {
        let Some(m) = self.math.as_ref() else { return };
        let file = m.file;
        let Some(text) = self.world.text_of(file) else { return };
        match m.range.clone() {
            Some(r) => {
                let old = text[r.clone()].to_string();
                let new = edit::math_build(Some(&old), body, block);
                if new == old { if let Some(m) = self.math.as_mut() { m.err = None; } return; }
                match edit::math_replace(&text, &r, &new) {
                    Ok(t) => {
                        if let Some(m) = self.math.as_mut() { m.range = Some(r.start..r.start + new.len()); }
                        // 조판에 실패하면 구간을 그대로 둔다
                        if !self.math_commit(t) { if let Some(m) = self.math.as_mut() { m.range = Some(r); } }
                    }
                    Err(e) => if let Some(m) = self.math.as_mut() { m.err = Some(e); },
                }
            }
            None => {
                if body.trim().is_empty() { return; }
                let src = edit::math_build(None, body, block);
                let off = m.caret_before.map(|p| p.off).unwrap_or(0);
                let mut w = edit::Work::new(text, off, off);
                match edit::math_insert(&mut w, &src) {
                    Ok(r) => {
                        if let Some(m) = self.math.as_mut() { m.range = Some(r); }
                        if !self.math_commit(w.text) { if let Some(m) = self.math.as_mut() { m.range = None; } }
                    }
                    Err(e) => if let Some(m) = self.math.as_mut() { m.err = Some(e); },
                }
            }
        }
    }

    fn math_delete(&mut self) {
        let Some(m) = self.math.as_ref() else { return };
        let file = m.file;
        let Some(r) = m.range.clone() else { self.math_cancel(); return };
        let Some(text) = self.world.text_of(file) else { return };
        match edit::math_replace(&text, &r, "") {
            Ok(t) => {
                let off = r.start.min(t.len());
                if let Some(m) = self.math.as_mut() { m.range = None; }
                if self.math_commit(t) {
                    if let Some(st) = self.undo.last_mut() { st.caret_after = Some(Pos { file, off }); }
                    self.math = None;
                    self.caret = Some(self.locate(Pos { file, off }, false, None));
                    self.msg = Some(("수식을 지웠습니다. 되돌리려면 Ctrl+Z를 누르세요.".into(), "info"));
                } else if let Some(m) = self.math.as_mut() { m.range = Some(r); }
            }
            Err(e) => if let Some(m) = self.math.as_mut() { m.err = Some(e); },
        }
    }

    /// Esc: 이 수식에서 고친 것을 모두 되돌린다.
    fn math_cancel(&mut self) {
        let Some(m) = self.math.take() else { return };
        if m.stepped {
            self.undo.pop();
            self.set_text(m.file, &m.base);
            if let Err(e) = self.compile() { self.msg = Some((format!("되돌리는 중 조판 오류: {e}"), "error")); }
        }
        self.caret = m.caret_before.map(|p| self.locate(p, true, None));
    }

    /// 다 고쳤다: 커서를 수식 바로 뒤에 둔다.
    fn math_done(&mut self) {
        let Some(m) = self.math.take() else { return };
        let pos = match m.range { Some(r) => Some(Pos { file: m.file, off: r.end }), None => m.caret_before };
        self.caret = pos.map(|p| self.locate(p, true, None));
    }

    fn math_view(&self) -> Value {
        let Some(m) = &self.math else { return Value::Null };
        let text = self.world.text_of(m.file).unwrap_or_default();
        let (body, block) = match &m.range {
            Some(r) if r.end <= text.len() => edit::math_parts(&text[r.clone()]),
            _ => (String::new(), false),
        };
        // 지면에서 이 수식의 글자들이 차지한 상자(첫 쪽에 놓인 부분)
        let mut bb: Option<(u32, f32, f32, f32, f32)> = None;
        if let Some(r) = &m.range {
            for g in &self.ix.glyphs {
                if g.kind != K_MATH || g.file != Some(m.file) || g.s as usize != r.start || g.e as usize != r.end { continue; }
                let (x0, x1) = (g.x0.min(g.x1), g.x0.max(g.x1));
                let (y0, y1) = (g.y - g.size * 0.9, g.y + g.size * 0.35);
                bb = Some(match bb {
                    None => (g.page, x0, y0, x1, y1),
                    Some(b) if b.0 == g.page => (b.0, b.1.min(x0), b.2.min(y0), b.3.max(x1), b.4.max(y1)),
                    Some(b) => b,
                });
            }
        }
        let (page, x, y, w, h) = match bb {
            Some(b) => (b.0, b.1, b.2, (b.3 - b.1).max(2.0), (b.4 - b.2).max(2.0)),
            None => (m.spot.0, m.spot.1, m.spot.2 - m.spot.3 * 0.9, 2.0, m.spot.3 * 1.25),
        };
        json!({ "page": page, "x": x, "y": y, "w": w, "h": h, "body": body, "block": block,
            "isNew": m.range.is_none(), "err": m.err })
    }

    // ───────────── 화면에 보낼 정보

    fn sel_view(&self) -> (Vec<Value>, String) {
        let Some((a, b)) = self.sel_range() else { return (vec![], String::new()) };
        let file = self.caret.unwrap().pos.file;
        let Some(v) = self.ix.by_file.get(&file) else { return (vec![], String::new()) };
        let i0 = v.partition_point(|x| (x.0 as usize) < a.saturating_sub(64));
        let mut gis: Vec<usize> = vec![];
        for &(s, gi) in &v[i0..] {
            if s as usize >= b { break; }
            let g = self.glyph(gi as usize);
            if (g.e as usize) > a && g.e > g.s { gis.push(gi as usize); }
        }
        // 글
        let src = self.world.text_of(file).unwrap_or_default();
        let mut text = String::new();
        let mut last_e: Option<usize> = None;
        let mut seen_s = usize::MAX;
        for &gi in &gis {
            let g = self.glyph(gi);
            if g.s as usize == seen_s { continue; }
            seen_s = g.s as usize;
            if let Some(le) = last_e {
                if (g.s as usize) > le && src.get(le..g.s as usize).is_some_and(|t| t.chars().any(|c| c.is_whitespace())) && !text.ends_with(' ') { text.push(' '); }
            }
            text.push_str(self.ix.text_of(gi));
            last_e = Some(g.e as usize);
        }
        // 사각형: 화면 순서로 같은 줄끼리 묶는다
        gis.sort();
        let mut rects: Vec<Value> = vec![];
        let mut cur: Option<(u32, u32, f32, f32, f32, f32)> = None; // page, line, x0, x1, y, size
        for gi in gis {
            let g = self.glyph(gi);
            let (s, e) = (g.s as usize, g.e as usize);
            let fx = |off: usize| g.x0 + (g.x1 - g.x0) * (off.clamp(s, e) - s) as f32 / (e - s).max(1) as f32;
            let (x0, x1) = (fx(a), fx(b));
            match &mut cur {
                Some(c) if c.0 == g.page && c.1 == g.line && x0 <= c.3 + g.size * 1.2 && x0 >= c.2 - 0.5 => { c.3 = c.3.max(x1); c.5 = c.5.max(g.size); }
                _ => {
                    if let Some(c) = cur.take() { rects.push(json!([c.0, c.2, c.4 - c.5 * 0.88, c.3 - c.2, c.5 * 1.2])); }
                    cur = Some((g.page, g.line, x0, x1, g.y, g.size));
                }
            }
        }
        if let Some(c) = cur { rects.push(json!([c.0, c.2, c.4 - c.5 * 0.88, c.3 - c.2, c.5 * 1.2])); }
        (rects, text)
    }

    pub fn view(&mut self) -> Value {
        let pages: Vec<Value> = self.doc.pages().iter().zip(&self.hashes).map(|(p, h)| {
            json!([p.frame.width().to_pt(), p.frame.height().to_pt(), h])
        }).collect();
        let (sel, sel_text) = self.sel_view();
        let mut fmt = [false; 4];
        let mut align = None::<String>;
        let mut where_ = Value::Null;
        if let Some(c) = &self.caret {
            if let Some(src) = self.world.source_of(c.pos.file) {
                let (a, b) = self.sel_range().unwrap_or((c.pos.off, c.pos.off));
                fmt = edit::fmt_state(src.text(), a, b);
                // 굵게는 지면에 찍힌 굵기도 본다(템플릿이 굵게 만든 글자)
                let (nb, n) = if a < b { self.bold_count(c.pos.file, a, b) } else {
                    match c.gi.map(|gi| self.glyph(gi).bold) { Some(1) => (1, 1), Some(0) => (0, 1), _ => (0, 0) }
                };
                if n > 0 && nb == n { fmt[0] = true; }
                // 밑줄·취소선도 지면에 그어진 선을 본다
                for (i, bit) in [(2usize, 1u8), (3, 2)] {
                    let on = if a < b { let (nd, n) = self.deco_count(c.pos.file, a, b, bit); n > 0 && nd == n }
                        else { c.gi.is_some_and(|gi| self.glyph(gi).deco & bit != 0) };
                    if on { fmt[i] = true; }
                }
                align = edit::align_state(src.text(), c.pos.off);
                let line = src.lines().byte_to_line(c.pos.off.min(src.text().len())).unwrap_or(0) + 1;
                where_ = json!({ "file": c.pos.file.vpath().get_without_slash(), "line": line });
            }
        }
        let look = self.look();
        // 커서가 든 표의 칸(줄·칸을 넣고 지울 수 있는 표일 때)
        let cell = self.caret.and_then(|c| {
            let t = self.world.text_of(c.pos.file)?;
            edit::table_where(&t, c.pos.off).map(|a| json!({ "col": a.col, "row": a.row, "cols": a.ncols, "rows": a.nrows }))
        });
        let dirty: Vec<String> = self.world.dirty_files().iter().map(|id| id.vpath().file_name().unwrap_or("").to_string()).collect();
        let msg = self.msg.clone();
        json!({
            "open": true,
            "title": self.title,
            "path": self.main_path.display().to_string(),
            "pages": pages,
            "caret": self.caret.map(|c| {
                // 빈 문단(Enter 직후)에는 글자가 없으므로, 그 문단이 놓일 자리를 어림해 그린다
                let (page, x, y) = match self.empty_cell_spot(&c) {
                    Some(s) => s,
                    None => { let (x, y) = self.empty_par_spot(&c).unwrap_or((c.x, c.y)); (c.page, x, y) }
                };
                json!({ "page": page, "x": x, "y": y - c.size * 0.88, "h": c.size * 1.2 })
            }),
            "lock": self.lock.as_ref().map(|l| json!({ "page": l.page, "x": l.x, "y": l.y, "w": l.w, "h": l.h, "reason": l.reason })),
            "sel": sel,
            "selText": sel_text,
            "fmt": { "bold": fmt[0], "italic": fmt[1], "underline": fmt[2], "strike": fmt[3], "align": align,
                "size": look.0.map(|x| (x as f64 * 10.0).round() / 10.0), "color": look.1.map(|c| format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])) },
            "rev": self.rev,
            "dirty": dirty,
            "canUndo": !self.undo.is_empty() || self.comp.is_some(),
            "canRedo": !self.redo.is_empty(),
            "msg": msg.as_ref().map(|m| m.0.clone()),
            "msgKind": msg.as_ref().map(|m| m.1),
            "where": where_,
            "ms": self.last_ms,
            "timing": self.timing,
            "problems": [],
            "elem": self.elem_view(),
            "math": self.math_view(),
            "cell": cell,
            "box": self.cbox.as_ref().and_then(|e| e.bx.as_ref()).map(|b| self.box_json(b, false)),
        })
    }

    /// 지금 화면에 보이는 조판(저장 안 한 고침 포함)을 PDF로. 실패하면 Typst의 오류 문장.
    pub fn export_pdf(&mut self) -> Result<Vec<u8>, String> {
        self.flush_comp();
        typst_pdf::pdf(&self.doc, &typst_pdf::PdfOptions::default())
            .map_err(|errs| errs.iter().map(|e| e.message.to_string()).collect::<Vec<_>>().join(" / "))
    }

    pub fn page_svg(&self, i: usize) -> Option<String> {
        self.doc.pages().get(i).map(|p| escape_stray_amp(typst_svg::svg(p, &Default::default())))
    }

    pub fn source_view(&self) -> Value {
        let Some(c) = &self.caret else { return json!({ "file": "", "text": "", "line": 0, "rev": self.rev }) };
        let Some(src) = self.world.source_of(c.pos.file) else { return json!({ "file": "", "text": "", "line": 0, "rev": self.rev }) };
        let line = src.lines().byte_to_line(c.pos.off.min(src.text().len())).unwrap_or(0) + 1;
        json!({ "file": c.pos.file.vpath().get_without_slash(), "text": src.text(), "line": line, "rev": self.rev })
    }
}

impl G {
    /// 낱말 선택이 글자 노드 밖으로 나가지 않도록 하는 아래 한계.
    fn node_start(&self, _text: &str) -> usize { 0 }
}

/// typst-svg 0.15.1은 링크 주소(`href`)의 `&`를 그대로 써서(`?year=2027&qnum=01`) SVG가 XML로 깨지고 쪽이 하얗게 나온다.
/// 엔티티(`&amp;`·`&#38;`·`&#x26;`)로 시작하지 않는 `&`만 `&amp;`로 바꾼다.
fn escape_stray_amp(svg: String) -> String {
    if !svg.contains('&') { return svg; }
    let b = svg.as_bytes();
    let is_entity = |i: usize| -> bool {
        let rest = &b[i + 1..b.len().min(i + 12)];
        let Some(end) = rest.iter().position(|&c| c == b';') else { return false };
        let name = &rest[..end];
        match name {
            [b'#', b'x' | b'X', hex @ ..] => !hex.is_empty() && hex.iter().all(u8::is_ascii_hexdigit),
            [b'#', dec @ ..] => !dec.is_empty() && dec.iter().all(u8::is_ascii_digit),
            _ => !name.is_empty() && name.iter().all(u8::is_ascii_alphanumeric),
        }
    };
    let mut out = String::with_capacity(svg.len() + 16);
    let mut last = 0;
    for (i, _) in svg.match_indices('&') {
        if !is_entity(i) {
            out.push_str(&svg[last..=i]);
            out.push_str("amp;");
            last = i + 1;
        }
    }
    out.push_str(&svg[last..]);
    out
}

#[cfg(test)]
mod pdf_tests {
    use super::*;

    #[test]
    fn stray_amp_in_link_is_escaped() {
        let s = r#"<a href="https://x.kr/a?year=2027&qnum=01" t="&amp;&#38;&#x26;&lt;">"#.to_string();
        assert_eq!(escape_stray_amp(s), r#"<a href="https://x.kr/a?year=2027&amp;qnum=01" t="&amp;&#38;&#x26;&lt;">"#);
    }

    #[test]
    fn export_example_pdf() {
        let main = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/hello/main.typ");
        let fonts = Arc::new(crate::world::load_fonts());
        let mut s = Session::open(&main, fonts).unwrap_or_else(|_| panic!("open failed"));
        let pdf = s.export_pdf().expect("pdf");
        assert!(pdf.starts_with(b"%PDF-"));
        assert!(pdf.len() > 10_000);
    }

    #[test]
    fn ai_sync_accept_discard() {
        let dir = std::env::temp_dir().join(format!("ete-ai-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let main = dir.join("main.typ");
        std::fs::write(&main, "= 제목\r\n\r\n#include \"ch.typ\"\r\n").unwrap();
        std::fs::write(dir.join("ch.typ"), "첫 문단입니다.\n\n둘째 문단입니다.\n").unwrap();
        let fonts = Arc::new(crate::world::load_fonts());
        let mut s = Session::open(&main, fonts).unwrap_or_else(|_| panic!("open failed"));
        let ctx = s.ai_context(Some(0));
        assert!(ctx.contains("Main file: `main.typ`") && ctx.contains("`ch.typ`"), "{ctx}");
        // 밖에서 두 파일을 고친다 → 읽어 들이고, 바뀐 곳 목록과 실행 취소 걸음이 생긴다
        std::fs::write(&main, "= 새 제목\r\n\r\n#include \"ch.typ\"\r\n").unwrap();
        std::fs::write(dir.join("ch.typ"), "첫 문단입니다.\n\n둘째 문단을 고쳤습니다.\n").unwrap();
        let mut orig = vec![];
        assert_eq!(s.ai_sync(&mut orig), Ok(true));
        let (list, steps) = s.ai_accept(&orig);
        assert_eq!((list.len(), steps), (2, 2));
        assert!(!s.is_dirty() && s.ai_untouched(steps));
        // Ctrl+Z 한 번이면 두 파일 모두 돌아온다(저장 전이라 '바뀜'으로 남는다)
        s.act(&json!({ "op": "undo" }));
        assert!(s.world.text_of(s.world.main).unwrap().starts_with("= 제목"));
        assert!(s.world.text_of(orig.iter().find(|b| b.id != s.world.main).unwrap().id).unwrap().contains("둘째 문단입니다."));
        assert!(s.is_dirty() && !s.ai_untouched(steps));
        s.act(&json!({ "op": "redo" }));
        // 통째로 버리면 디스크도 돌아온다
        s.ai_discard(&orig, steps).unwrap();
        assert_eq!(std::fs::read_to_string(&main).unwrap(), "= 제목\r\n\r\n#include \"ch.typ\"\r\n");
        assert_eq!(std::fs::read_to_string(dir.join("ch.typ")).unwrap(), "첫 문단입니다.\n\n둘째 문단입니다.\n");
        assert!(!s.is_dirty());
        // 조판을 깨는 수정은 오류로 알리고, 버리면 다시 조판된다
        std::fs::write(dir.join("ch.typ"), "첫 문단입니다. #nosuchfn()\n").unwrap();
        let mut orig = vec![];
        let err = s.ai_sync(&mut orig).unwrap_err();
        assert!(err.contains("ch.typ"), "{err}");
        s.ai_discard(&orig, 0).unwrap();
        assert_eq!(s.ai_sync(&mut vec![]), Ok(false));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod math_tests {
    use super::*;

    fn open(name: &str, src: &str) -> Session {
        let dir = std::env::temp_dir().join(format!("ete-math-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let main = dir.join("main.typ");
        std::fs::write(&main, src).unwrap();
        let fonts = Arc::new(crate::world::load_fonts());
        Session::open(&main, fonts).unwrap_or_else(|_| panic!("open failed"))
    }

    #[test]
    fn math_glyph_kinds() {
        let s = open("kinds", "Circle $pi r^2$ ok.

$ sum_(i=1)^n i $
");
        let m: Vec<_> = s.ix.glyphs.iter().filter(|g| g.kind == K_MATH).collect();
        assert_eq!(m.len(), 9);
        assert!(m[..3].iter().all(|g| (g.s, g.e) == (7, 15)));
        let s = open("kinds2", "#set math.equation(numbering: \"(1)\")
$ integral_0^1 x^2 dif x = 1/3 $
");
        // `dif`의 d는 표준 라이브러리에서 오지만 수식의 글자로 친다
        let d = s.ix.glyphs.iter().position(|g| s.ix.item_text[g.item as usize] == "d").unwrap();
        assert_eq!(s.ix.glyphs[d].kind, K_MATH);
        assert_eq!(s.ix.glyphs.iter().filter(|g| g.kind == K_MATH).count(), 10);
    }

    #[test]
    fn math_edit_flow() {
        let mut s = open("flow", "Circle $pi r^2$ ok.
");
        let g = s.ix.glyphs.iter().find(|g| g.kind == K_MATH).unwrap().clone();
        s.act(&json!({ "op": "click", "page": 0, "x": (g.x0 + g.x1) / 2.0, "y": g.y - 2.0 }));
        assert_eq!(s.math_view()["body"], "pi r^2");
        s.act(&json!({ "op": "mathSet", "body": "pi r^2 h", "block": false }));
        s.act(&json!({ "op": "mathSet", "body": "pi r^3", "block": true }));
        assert_eq!(s.world.text_of(s.math.as_ref().unwrap().file).unwrap(), "Circle $ pi r^3 $ ok.
");
        s.act(&json!({ "op": "mathSet", "body": "pi \"r", "block": true }));
        assert!(s.math_view()["err"].is_string());
        s.act(&json!({ "op": "mathDone" }));
        let file = s.caret.unwrap().pos.file;
        assert_eq!(s.world.text_of(file).unwrap(), "Circle $ pi r^3 $ ok.
");
        s.act(&json!({ "op": "undo" }));
        assert_eq!(s.world.text_of(file).unwrap(), "Circle $pi r^2$ ok.
");
        // 새 수식 넣기와 지우기
        s.act(&json!({ "op": "redo" }));
        s.act(&json!({ "op": "mathNew" }));
        s.act(&json!({ "op": "mathSet", "body": "x", "block": false }));
        s.act(&json!({ "op": "mathSet", "body": "x^2", "block": false }));
        s.act(&json!({ "op": "mathDone" }));
        assert_eq!(s.world.text_of(file).unwrap(), "Circle $ pi r^3 $$x^2$ ok.
");
        s.act(&json!({ "op": "undo" }));
        assert_eq!(s.world.text_of(file).unwrap(), "Circle $ pi r^3 $ ok.
");
        let g = s.ix.glyphs.iter().find(|g| g.kind == K_MATH).unwrap().clone();
        s.act(&json!({ "op": "click", "page": 0, "x": (g.x0 + g.x1) / 2.0, "y": g.y - 2.0 }));
        s.act(&json!({ "op": "mathDelete" }));
        assert_eq!(s.world.text_of(file).unwrap(), "Circle ok.
");
    }

    #[test]
    fn paste_parts() {
        let mut s = open("parts", "Hello world.
");
        let g = s.ix.glyphs.iter().find(|g| s.ix.item_text[g.item as usize].get(g.tr.0 as usize..g.tr.1 as usize) == Some("w")).unwrap().clone();
        s.act(&json!({ "op": "click", "page": 0, "x": g.x0 - 0.01, "y": g.y - 2.0 }));
        let parts = json!([{ "text": "area " }, { "math": "pi r^2", "block": false }, { "text": ", and " }]);
        s.act(&json!({ "op": "insertParts", "parts": parts }));
        let file = s.caret.unwrap().pos.file;
        assert_eq!(s.world.text_of(file).unwrap(), "Hello area $pi r^2$, and world.
");
        s.act(&json!({ "op": "undo" }));
        assert_eq!(s.world.text_of(file).unwrap(), "Hello world.
");
    }
}
