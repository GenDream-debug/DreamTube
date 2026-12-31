//! Thumbnail/avatar memory: a bounded image cache.
//!
//! gpui keeps every image it has ever decoded unless an image cache is given, so
//! browsing for a while grows memory without limit. This cache keeps recently
//! shown images and frees the rest whenever the user moves to another page, and
//! while one long page is scrolled, the images that went off screen.
use futures::channel::oneshot;
use gpui_kit::*;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock, mpsc};

/// Default web image budget at intermediate DPI (854x480), keeping their
/// shape: cards get 1280x720 thumbnails but draw them about 350 px wide, so
/// decoding them whole took 3.7 MB each (and as much again on the GPU). Wide
/// channel banners still come out about 1570 px wide.
const MAX_PIXELS: u64 = 854 * 480;

type LoadResult = Result<Arc<RenderImage>, ImageCacheError>;

enum Own {
    Loading(HashSet<EntityId>),
    Done(LoadResult),
}

enum Slot {
    /// app assets (logo SVGs and such): gpui's own loader
    Gpui(ImageCacheItem),
    /// web images: fetched and downscaled here
    Web {
        state: Rc<RefCell<Own>>,
        _task: Task<()>,
    },
}

impl Slot {
    fn get(&self) -> Option<LoadResult> {
        match self {
            Slot::Gpui(i) => i.get(),
            Slot::Web { state, .. } => match &*state.borrow() {
                Own::Done(r) => Some(r.clone()),
                Own::Loading(_) => None,
            },
        }
    }

    fn use_image(&self, window: &Window) -> Option<LoadResult> {
        match self {
            Slot::Gpui(i) => i.use_image(window),
            Slot::Web { state, .. } => match &mut *state.borrow_mut() {
                Own::Done(r) => Some(r.clone()),
                Own::Loading(views) => {
                    views.insert(window.current_view());
                    None
                }
            },
        }
    }

    fn new(resource: &Resource, pixels: u64, cx: &mut App) -> Self {
        let url = match resource {
            Resource::Uri(u) if u.starts_with("http") => u.to_string(),
            _ => return Slot::Gpui(ImageCacheItem::new(resource, cx)),
        };
        let state = Rc::new(RefCell::new(Own::Loading(HashSet::default())));
        let weak = Rc::downgrade(&state);
        let cache_key = key(resource);
        let task = cx.spawn(async move |cx| {
            let result = fetch_in_background(url, pixels)
                .await
                .map_err(|e| ImageCacheError::Other(Arc::new(e)));
            let Some(state) = weak.upgrade() else { return };
            let bytes = result.as_ref().map(size_of).unwrap_or(0);
            let prev = std::mem::replace(&mut *state.borrow_mut(), Own::Done(result));
            if let Own::Loading(views) = prev {
                cx.update(|cx| {
                    if let Some(images) = cx.try_global::<Images>().map(|i| i.0.clone()) {
                        images.update(cx, |cache, cx| {
                            if let Some(entry) = cache.items.get_mut(&cache_key) {
                                record_bytes(&mut entry.bytes, &mut cache.total, bytes);
                            }
                            cache.schedule_trim(cx);
                        });
                    }
                    for v in views {
                        cx.notify(v);
                    }
                });
            }
        });
        Slot::Web { state, _task: task }
    }
}

type ImageRequest = (
    String,
    u64,
    oneshot::Sender<anyhow::Result<Arc<RenderImage>>>,
);

/// Keep blocking HTTP off GPUI's workers and bound concurrent downloads.
async fn fetch_in_background(url: String, pixels: u64) -> anyhow::Result<Arc<RenderImage>> {
    static QUEUE: OnceLock<mpsc::Sender<ImageRequest>> = OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        let (sender, receiver) = mpsc::channel::<ImageRequest>();
        let receiver = Arc::new(Mutex::new(receiver));
        for _ in 0..8 {
            let receiver = receiver.clone();
            std::thread::spawn(move || {
                loop {
                    let job = receiver.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    let Ok((url, pixels, result)) = job else {
                        break;
                    };
                    if !result.is_canceled() {
                        let outcome = fetch_decode(&url, pixels, || result.is_canceled());
                        let _ = result.send(outcome);
                    }
                }
            });
        }
        sender
    });
    let (send, receive) = oneshot::channel();
    queue
        .send((url, pixels, send))
        .map_err(|_| anyhow::anyhow!("image workers unavailable"))?;
    receive.await?
}

/// Downloads an image and decodes it (BGRA, like gpui), shrinking oversized ones.
fn fetch_decode(
    url: &str,
    pixels: u64,
    cancelled: impl Fn() -> bool,
) -> anyhow::Result<Arc<RenderImage>> {
    if cancelled() {
        return Err(anyhow::anyhow!("cancelled"));
    }
    let bytes = crate::api::http::get_bytes(url, &[])?;
    if cancelled() {
        return Err(anyhow::anyhow!("cancelled"));
    }
    if let Some(frames) = animated(&bytes) {
        return Ok(Arc::new(RenderImage::new(frames)));
    }
    let img = image::load_from_memory(&bytes)?;
    let (w, h) = (img.width(), img.height());
    let mut rgba = if w as u64 * h as u64 > pixels {
        let k = (pixels as f64 / (w as f64 * h as f64)).sqrt() as f32;
        let (nw, nh) = (
            ((w as f32 * k).round() as u32).max(1),
            ((h as f32 * k).round() as u32).max(1),
        );
        image::imageops::resize(
            &img.into_rgba8(),
            nw,
            nh,
            image::imageops::FilterType::Triangle,
        )
    } else {
        img.into_rgba8()
    };
    for px in rgba.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    Ok(Arc::new(RenderImage::new(smallvec::smallvec![
        image::Frame::new(rgba)
    ])))
}

/// Animated images are kept this small (they're drawn at most 240px wide), cut
/// off after this many frames, and shrunk further to fit a memory budget, so one
/// GIF can't take much memory.
const ANIM_MAX: u32 = 240;
const ANIM_FRAMES: usize = 150;
const ANIM_BUDGET: f32 = 6.0 * 1024.0 * 1024.0;

/// Every frame of an animated GIF or WebP (BGRA, scaled down), or None for a still image.
fn animated(bytes: &[u8]) -> Option<smallvec::SmallVec<[image::Frame; 1]>> {
    use image::AnimationDecoder;
    use std::io::Cursor;
    let frames: Vec<image::Frame> = match image::guess_format(bytes).ok()? {
        image::ImageFormat::Gif => image::codecs::gif::GifDecoder::new(Cursor::new(bytes))
            .ok()?
            .into_frames()
            .take(ANIM_FRAMES)
            .collect::<Result<_, _>>()
            .ok()?,
        image::ImageFormat::WebP => {
            let d = image::codecs::webp::WebPDecoder::new(Cursor::new(bytes)).ok()?;
            if !d.has_animation() {
                return None;
            }
            d.into_frames()
                .take(ANIM_FRAMES)
                .collect::<Result<_, _>>()
                .ok()?
        }
        _ => return None,
    };
    if frames.len() < 2 {
        return None;
    }
    // long animations keep every other frame, each shown twice as long
    let step = if frames.len() > 40 { 2 } else { 1 };
    let count = frames.len().div_ceil(step);
    let (fw, fh) = frames[0].buffer().dimensions();
    let fit = (ANIM_BUDGET / (count as f32 * 4.0 * fw.max(1) as f32 * fh.max(1) as f32)).sqrt();
    let k = (ANIM_MAX as f32 / fw.max(1) as f32)
        .min(ANIM_MAX as f32 / fh.max(1) as f32)
        .min(fit)
        .min(1.0);
    Some(
        frames
            .into_iter()
            .step_by(step)
            .map(|f| {
                // a frame time of 0-10 ms means "default" in GIFs; browsers show those for 100 ms
                let (n, d) = f.delay().numer_denom_ms();
                let (n, d) = if d == 0 || n as f32 / (d as f32) <= 10.0 {
                    (100, 1)
                } else {
                    (n, d)
                };
                let delay = image::Delay::from_numer_denom_ms(n * step as u32, d);
                let buf = f.into_buffer();
                let (w, h) = buf.dimensions();
                let mut buf = if k < 1.0 {
                    image::imageops::resize(
                        &buf,
                        ((w as f32 * k) as u32).max(1),
                        ((h as f32 * k) as u32).max(1),
                        image::imageops::FilterType::Triangle,
                    )
                } else {
                    buf
                };
                for px in buf.chunks_exact_mut(4) {
                    px.swap(0, 2);
                }
                image::Frame::from_parts(buf, 0, 0, delay)
            })
            .collect(),
    )
}

/// Decoded images above this are freed, least recently shown first.
const BUDGET_BYTES: usize = 32 * 1024 * 1024;
const MAX_ENTRIES: usize = 256;
const STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

/// On the current page, an image last drawn this long before the newest draw has
/// scrolled off screen (everything on screen is drawn in the same frame).
const OFF_SCREEN_AFTER: std::time::Duration = std::time::Duration::from_secs(1);

/// Selects cache keys to evict: stale/unseen entries first, then oldest
/// `(used_gen, used_tick)` entries until `total <= budget * 3 / 4` and count <= `max_entries`.
/// Each tuple is `(key, used_gen, used_tick, bytes, is_stale)`.
fn select_evictions(
    entries: &[(u64, u64, u64, usize, bool)],
    mut total: usize,
    budget: usize,
    max_entries: usize,
) -> Vec<u64> {
    let mut evicted = Vec::new();
    let mut remaining = entries.len();
    // Phase 1: eagerly drop stale unseen entries even when near/under budget.
    for &(k, _, _, bytes, is_stale) in entries {
        if is_stale {
            evicted.push(k);
            total = total.saturating_sub(bytes);
            remaining = remaining.saturating_sub(1);
        }
    }
    if total <= budget && remaining <= max_entries {
        return evicted;
    }
    // Phase 2: evict remaining entries oldest-first until comfortably within bounds.
    let target = budget * 3 / 4;
    let mut candidates: Vec<(u64, u64, u64, usize)> = entries
        .iter()
        .filter(|&&(_, _, _, _, is_stale)| !is_stale)
        .map(|&(k, g, t, b, _)| (g, t, k, b))
        .collect();
    candidates.sort_unstable();
    for (_, _, k, bytes) in candidates {
        if total <= target && remaining <= max_entries {
            break;
        }
        evicted.push(k);
        total = total.saturating_sub(bytes);
        remaining = remaining.saturating_sub(1);
    }
    evicted
}

/// How many times a scroll trim retries while the cache stays over budget (what
/// is on screen alone may be over it, e.g. on a very large window).
const TRIM_ATTEMPTS: u32 = 5;

struct Entry {
    item: Slot,
    /// navigation generation in which it was last drawn
    used_gen: u64,
    /// render counter when it was last drawn (orders entries of the same generation)
    used_tick: u64,
    /// when it was last drawn
    used_at: std::time::Instant,
    bytes: usize,
}

pub struct LruImageCache {
    items: HashMap<u64, Entry>,
    gen_: u64,
    tick: u64,
    /// sum of `bytes` over `items`
    total: usize,
    /// a trim of the current page is scheduled
    trim_pending: bool,
}

#[derive(Clone)]
pub struct Images(pub Entity<LruImageCache>);
impl Global for Images {}

pub fn init(cx: &mut App) -> Entity<LruImageCache> {
    let e = cx.new(|_| LruImageCache {
        items: HashMap::new(),
        gen_: 0,
        tick: 0,
        total: 0,
        trim_pending: false,
    });
    cx.set_global(Images(e.clone()));
    // STREAMTUBE_IMAGE_STATS=<file>: write what the cache holds every few seconds (diagnostics)
    if let Some(path) = std::env::var_os("STREAMTUBE_IMAGE_STATS") {
        let e2 = e.clone();
        cx.spawn(async move |cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(4))
                    .await;
                let line = cx.update(|cx| {
                    let c = e2.read(cx);
                    let mut sizes: Vec<(usize, String)> = c
                        .items
                        .values()
                        .filter_map(|e| {
                            e.item
                                .get()
                                .and_then(|r| r.ok())
                                .map(|i| (size_of(&i), format!("{:?}", i.size(0))))
                        })
                        .collect();
                    sizes.sort_by(|a, b| b.0.cmp(&a.0));
                    let total: usize = sizes.iter().map(|s| s.0).sum();
                    format!(
                        "images={} decoded={}MB largest={:?}
",
                        sizes.len(),
                        total / 1048576,
                        sizes.iter().take(5).map(|s| &s.1).collect::<Vec<_>>()
                    )
                });
                use std::io::Write;
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                {
                    let _ = f.write_all(line.as_bytes());
                }
            }
        })
        .detach();
    }
    e
}

fn key(r: &Resource) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    r.hash(&mut h);
    h.finish()
}

fn size_of(img: &Arc<RenderImage>) -> usize {
    let s = img.size(0);
    (s.width.0.max(0) as usize) * (s.height.0.max(0) as usize) * 4 * img.frame_count().max(1)
}

impl ImageCache for LruImageCache {
    fn peek(&self, resource: &Resource) -> Option<LoadResult> {
        let base = key(resource);
        [MAX_PIXELS, 640 * 360, 1280 * 720, 0]
            .into_iter()
            .find_map(|p| self.items.get(&(base ^ p))?.item.get())
    }

    fn load(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        self.tick += 1;
        let (g, t, now) = (self.gen_, self.tick, std::time::Instant::now());
        let pixels = match window.scale_factor() {
            scale if scale >= 2.0 => 1280 * 720,
            scale if scale <= 1.0 => 640 * 360,
            _ => MAX_PIXELS,
        };
        let e = self
            .items
            .entry(key(resource) ^ pixels)
            .or_insert_with(|| Entry {
                item: Slot::new(resource, pixels, cx),
                used_gen: g,
                used_tick: t,
                used_at: now,
                bytes: 0,
            });
        e.used_gen = g;
        e.used_tick = t;
        e.used_at = now;
        let r = e.item.use_image(window);
        if e.bytes == 0 {
            if let Some(Ok(img)) = &r {
                record_bytes(&mut e.bytes, &mut self.total, size_of(img));
            }
        }
        self.schedule_trim(cx);
        r
    }
}

// Completion and drawing may both observe the same decoded image.
fn record_bytes(entry: &mut usize, total: &mut usize, bytes: usize) {
    if *entry == 0 {
        *entry = bytes;
        *total += bytes;
    }
}

impl LruImageCache {
    fn schedule_trim(&mut self, cx: &mut App) {
        // Scrolling a long page draws new images without navigating, so nothing
        // else would bring the cache back within budget: free what went off screen
        // shortly after (once the scroll has settled into a frame).
        if (self.total > BUDGET_BYTES || self.items.len() > MAX_ENTRIES) && !self.trim_pending {
            if let Some(images) = cx.try_global::<Images>().map(|i| i.0.clone()) {
                self.trim_pending = true;
                cx.spawn(async move |cx| {
                    let mut wait = std::time::Duration::from_millis(500);
                    // A quick flick can draw past the budget in less than
                    // OFF_SCREEN_AFTER, so nothing is off screen yet when the first
                    // trim runs. Then redraw (so what's on screen gets a newer draw
                    // time) and try again, a few times, until within budget.
                    for attempt in 0..TRIM_ATTEMPTS {
                        cx.background_executor().timer(wait).await;
                        wait = OFF_SCREEN_AFTER + std::time::Duration::from_millis(100);
                        let (freed, over) = cx.update(|cx| {
                            images.update(cx, |c, cx| {
                                let freed = c.trim_off_screen(cx);
                                (freed, c.total > BUDGET_BYTES || c.items.len() > MAX_ENTRIES)
                            })
                        });
                        cx.update(|cx| {
                            // a view that wasn't redrawn may still show a freed picture
                            if freed {
                                crate::ui::app::refresh_all_pages(cx);
                            } else if over {
                                cx.refresh_windows();
                            }
                        });
                        if !over || attempt + 1 == TRIM_ATTEMPTS {
                            break;
                        }
                    }
                    cx.update(|cx| images.update(cx, |c, _| c.trim_pending = false));
                })
                .detach();
            }
        }
    }

    /// Frees images not drawn on the current page (and stale unseen ones).
    fn trim(&mut self, cx: &mut App) -> bool {
        let gen_ = self.gen_;
        let now = std::time::Instant::now();
        self.trim_where(
            |e| e.used_gen < gen_,
            |e| {
                e.used_gen + 2 <= gen_
                    || now.saturating_duration_since(e.used_at) >= STALE_AFTER
                    || (e.bytes == 0 && e.used_gen < gen_)
            },
            cx,
        )
    }

    /// Like `trim`, and also frees images of the current page that were scrolled
    /// off screen (not drawn in the newest frame).
    fn trim_off_screen(&mut self, cx: &mut App) -> bool {
        let Some(newest) = self.items.values().map(|e| e.used_at).max() else {
            return false;
        };
        let gen_ = self.gen_;
        let now = std::time::Instant::now();
        self.trim_where(
            |e| e.used_gen < gen_ || e.used_at + OFF_SCREEN_AFTER < newest,
            |e| {
                e.used_gen + 2 <= gen_
                    || now.saturating_duration_since(e.used_at) >= STALE_AFTER
                    || (e.bytes == 0 && e.used_gen < gen_)
            },
            cx,
        )
    }

    /// Frees stale unseen entries and, if over budget or entry cap, evicts oldest
    /// eligible entries until comfortably within bounds.
    fn trim_where(
        &mut self,
        may_free: impl Fn(&Entry) -> bool,
        is_stale: impl Fn(&Entry) -> bool,
        cx: &mut App,
    ) -> bool {
        let eligible: Vec<(u64, u64, u64, usize, bool)> = self
            .items
            .iter()
            .filter(|(_, e)| may_free(e))
            .map(|(k, e)| (*k, e.used_gen, e.used_tick, e.bytes, is_stale(e)))
            .collect();
        if eligible.is_empty() {
            return false;
        }
        let victims = select_evictions(&eligible, self.total, BUDGET_BYTES, MAX_ENTRIES);
        let mut freed = false;
        for k in victims {
            if let Some(e) = self.items.remove(&k) {
                self.total = self.total.saturating_sub(e.bytes);
                if let Some(Ok(img)) = e.item.get() {
                    cx.drop_image(img, None);
                }
                freed = true;
            }
        }
        freed
    }
}

/// Called when the user navigates: images drawn from now on belong to the new page.
/// A moment later (once the new page has drawn), images over budget are freed and
/// the pages kept for Back/Forward are told to redraw, so they reload what they need.
pub fn on_navigate(cx: &mut App) {
    let Some(images) = cx.try_global::<Images>().map(|i| i.0.clone()) else {
        return;
    };
    images.update(cx, |c, _| c.gen_ += 1);
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(std::time::Duration::from_millis(1500))
            .await;
        let _ = cx.update(|cx| {
            let freed = images.update(cx, |c, cx| c.trim(cx));
            if freed {
                crate::ui::app::refresh_all_pages(cx);
            }
        });
    })
    .detach();
}

/// Called when a tab closes: aggressively releases unseen/older-gen GPU textures shortly after.
pub fn on_tab_closed(cx: &mut App) {
    let Some(images) = cx.try_global::<Images>().map(|i| i.0.clone()) else {
        return;
    };
    images.update(cx, |c, _| c.gen_ += 1);
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(std::time::Duration::from_millis(200))
            .await;
        let _ = cx.update(|cx| {
            let freed = images.update(cx, |c, cx| c.trim(cx));
            if freed {
                crate::ui::app::refresh_all_pages(cx);
            }
        });
    })
    .detach();
}

pub fn clear(cx: &mut App) {
    let cache = cx.global::<Images>().0.clone();
    let bytes = cache.update(cx, |cache, cx| {
        for (_, entry) in cache.items.drain() {
            if let Some(Ok(image)) = entry.item.get() {
                cx.drop_image(image, None);
            }
        }
        std::mem::take(&mut cache.total)
    });
    crate::ui::toast(cx, format!("−{:.1} MiB", bytes as f64 / 1048576.0));
    cx.refresh_windows();
}

#[cfg(test)]
mod tests {
    use super::select_evictions;

    #[test]
    fn eviction_respects_budget_and_stale_generations() {
        // (key, used_gen, used_tick, bytes, is_stale)
        let entries = vec![
            (1, 0, 1, 100, true),  // stale: always evicted first
            (2, 1, 2, 400, false), // oldest non-stale
            (3, 1, 3, 400, false),
            (4, 2, 4, 200, false),
        ];
        // total=1100, budget=900 -> drops stale (1) -> 1000 > 900 -> evicts (2) -> 600 <= 675
        let evicted = select_evictions(&entries, 1100, 900, 10);
        assert_eq!(evicted, vec![1, 2]);

        // Under byte budget, but over entry cap: evicts oldest non-stale down to max_entries
        let evicted_cap = select_evictions(&entries, 1100, 10_000, 2);
        assert_eq!(evicted_cap, vec![1, 2]);

        // Under both budget and cap: only stale entry is evicted
        let evicted_stale = select_evictions(&entries, 1100, 10_000, 10);
        assert_eq!(evicted_stale, vec![1]);
    }
}

#[cfg(test)]
mod accounting_tests {
    use super::{BUDGET_BYTES, record_bytes};

    #[test]
    fn completed_image_counts_before_redraw_and_only_once() {
        let mut total = BUDGET_BYTES - 1;
        let mut entry = 0;
        record_bytes(&mut entry, &mut total, 4);
        assert_eq!(total, BUDGET_BYTES + 3);
        record_bytes(&mut entry, &mut total, 4);
        assert_eq!(total, BUDGET_BYTES + 3);
    }
}
