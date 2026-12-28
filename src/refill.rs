use std::alloc::{Allocator as _, Layout, System};
use std::ops::{Deref, DerefMut};
use std::ptr::NonNull;

pub(crate) fn new(size: usize) -> Box<dyn DerefMut<Target = [u8]>> {
    let layout = Layout::from_size_align(size, 1).unwrap();
    let slab = System.allocate(layout).unwrap();
    Box::new(Handle {
        slab,
        requested_size: size,
    })
}

struct Handle {
    slab: NonNull<[u8]>,
    requested_size: usize,
}

impl Deref for Handle {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        unsafe { self.slab.as_ref() }
    }
}

impl DerefMut for Handle {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { self.slab.as_mut() }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let layout = Layout::from_size_align(self.requested_size, 1).unwrap();
        unsafe { System.deallocate(self.slab.cast::<u8>(), layout) }
    }
}
