//! Keep layout construction from retaining an intermediate ANSI row vector.
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

struct Meter;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
unsafe impl GlobalAlloc for Meter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let live = LIVE.fetch_add(layout.size(), Relaxed) + layout.size();
            PEAK.fetch_max(live, Relaxed);
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Relaxed);
        unsafe { System.dealloc(ptr, layout) };
    }
}
#[global_allocator]
static ALLOCATOR: Meter = Meter;

#[test]
fn paragraph_layout_allocation_budget() {
    let blocks = 8192;
    let source = "a\n\n".repeat(blocks);
    let doc = mdv::parse(&source);
    let style = mdv::Style::default();
    let baseline = LIVE.load(Relaxed);
    PEAK.store(baseline, Relaxed);
    let layout = mdv::reader::Layout::new(&doc, &source, 118, &style);
    let allocated = PEAK.load(Relaxed) - baseline;
    assert_eq!(layout.rows.len(), blocks * 2 - 1);
    assert!(
        allocated <= blocks * 400,
        "layout peak allocation: {allocated}"
    );
}
