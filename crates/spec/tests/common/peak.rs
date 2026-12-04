// Per-test-thread counterpart of tracemalloc's peak. Other test threads and
// fixture decoding do not contribute to the operation's allocation count.
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

thread_local! {
    static BYTES: Cell<Option<(isize, isize)>> = const { Cell::new(None) };
}
struct Counter;
#[global_allocator]
static COUNTER: Counter = Counter;

fn change(delta: isize) {
    let _ = BYTES.try_with(|bytes| {
        if let Some((live, peak)) = bytes.get() {
            let new = live + delta;
            bytes.set(Some((new, new.max(peak))));
        }
    });
}
unsafe impl GlobalAlloc for Counter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = System.alloc(layout);
        if !ptr.is_null() {
            change(layout.size() as isize);
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        change(-(layout.size() as isize));
        System.dealloc(ptr, layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let new = System.realloc(ptr, layout, size);
        if !new.is_null() {
            change(size as isize - layout.size() as isize);
        }
        new
    }
}
pub fn measure<T>(f: impl FnOnce() -> T) -> (T, isize) {
    BYTES.set(Some((0, 0)));
    let answer = f();
    (answer, BYTES.take().unwrap().1)
}
