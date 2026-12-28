#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use lgalloc::new;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) use system::new;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod system {
    use std::alloc::{Allocator as _, Layout, System};
    use std::ops::{Deref, DerefMut};
    use std::ptr::NonNull;

    pub(crate) fn new(size: usize) -> Box<dyn DerefMut<Target = [u8]> + Send> {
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

    unsafe impl Send for Handle {}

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
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod lgalloc {
    use std::ops::{Deref, DerefMut};
    use std::ptr::NonNull;
    use std::slice;

    pub(crate) fn new(size: usize) -> Box<dyn DerefMut<Target = [u8]> + Send> {
        let (pointer, capacity, handle) = lgalloc::allocate::<u8>(size).unwrap();
        let handle = Some(handle);
        Box::new(Handle {
            handle,
            pointer,
            capacity,
        })
    }

    struct Handle {
        handle: Option<lgalloc::Handle>,
        pointer: NonNull<u8>,
        capacity: usize,
    }

    unsafe impl Send for Handle {}

    impl Deref for Handle {
        type Target = [u8];

        fn deref(&self) -> &Self::Target {
            unsafe { slice::from_raw_parts(self.pointer.as_ptr(), self.capacity) }
        }
    }

    impl DerefMut for Handle {
        fn deref_mut(&mut self) -> &mut Self::Target {
            unsafe { slice::from_raw_parts_mut(self.pointer.as_ptr(), self.capacity) }
        }
    }

    impl Drop for Handle {
        fn drop(&mut self) {
            lgalloc::deallocate(self.handle.take().unwrap());
        }
    }
}
