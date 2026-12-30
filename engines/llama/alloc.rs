//! Bound Rust allocations while executing a model-supplied chat template.
//! MiniJinja charges returned values to fuel. A formatter or filter may allocate
//! its intermediate result first. Native weights and contexts use other allocators.
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

#[global_allocator]
static ALLOCATOR: Allocator = Allocator;
struct Allocator;

thread_local!(static LEFT: Cell<usize> = const { Cell::new(usize::MAX) });

pub fn bounded<T>(render: impl FnOnce() -> T) -> T {
    let saved = LEFT.replace(128 << 20);
    let result = render();
    LEFT.set(saved);
    result
}

// Never refund a freed block within the render. Bound total allocation,
// including repeated temporary strings, without tracking individual pointers.
fn charge(size: usize) -> bool {
    LEFT.try_with(|left| {
        let budget = left.get();
        if budget == usize::MAX {
            return true;
        }
        let Some(next) = budget.checked_sub(size) else {
            return false;
        };
        left.set(next);
        true
    })
    .unwrap_or(true)
}

// SAFETY: All successful allocations and every deallocation go to System
// with unchanged layouts. A refusal returns null without touching the block.
unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if !charge(layout.size()) {
            return std::ptr::null_mut();
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        if !charge(size.saturating_sub(layout.size())) {
            return std::ptr::null_mut();
        }
        unsafe { System.realloc(ptr, layout, size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn template_budget_only_applies_during_rendering() {
        let mut bytes = Vec::<u8>::with_capacity(16);
        assert!(super::bounded(|| bytes.try_reserve_exact(129 << 20)).is_err());
        assert!(bytes.try_reserve_exact(129 << 20).is_ok());
    }
}
