//! Mmsg impl.

pub use store::SockAddrStore;
pub use store::{MmsgHdrStore, Const, Mutable};
pub type MmsgHdr<'a, 'b, 'iov, 'ctrl> = MmsgHdrStore<'a, 'b, 'iov, 'ctrl, Const>;
pub type MmsgHdrMut<'a, 'b, 'iov, 'ctrl> = MmsgHdrStore<'a, 'b, 'iov, 'ctrl, Mutable>;

mod store {
    use std::{mem, ptr};
    use std::marker::PhantomData;
    use std::io::{IoSlice, IoSliceMut};
    use std::net::SocketAddr;
    use socket2::{SockAddr, SockAddrStorage};
    use libc::mmsghdr;

    /// Marker.
    #[derive(Debug, Clone, Copy)]
    pub struct Const {}

    /// Marker.
    #[derive(Debug, Clone, Copy)]
    pub struct Mutable {}

    /// # Safety: mmsghdr is POD.
    unsafe impl<'a, 'b, 'iov, 'ctrl, M> Send for MmsgHdrStore<'a, 'b, 'iov, 'ctrl, M> {}

    /// # Safety: Inner pointers come from references ruled by the borrow-checker,
    /// thereby mutable pointers which point to the same memory address cant co-exist.
    ///
    /// We provide a thin and limited interface that neither [`Const`] nor &[`Mutable`]
    /// can have mutable access to the internal data, while restriction of mutable access
    /// behind `&mut`[`Mutable`] will be enforced by the borrow-checker.
    unsafe impl<'a, 'b, 'iov, 'ctrl, M> Sync for MmsgHdrStore<'a, 'b, 'iov, 'ctrl, M> {}

    /// Represent [`libc::mmsghdr`].
    #[repr(C)]
    pub struct MmsgHdrStore<'a, 'b, 'iov, 'ctrl, M> {
        pub(crate) store: mmsghdr,
        _type: PhantomData<M>,
        _lifetime: PhantomData<(&'a (), &'b (), &'iov (), &'ctrl ())>,
    }

    impl<'a, 'b, 'iov, 'ctrl, M> MmsgHdrStore<'a, 'b, 'iov, 'ctrl, M> {
        /// New zeroed storage.
        pub const fn new() -> Self {
            Self {
                store: unsafe { mem::zeroed::<mmsghdr>() },
                _type: PhantomData,
                _lifetime: PhantomData,
            }
        }

        /// Return the byte count written by the system call.
        pub const fn nbytes(&self) -> u32 {
            self.store.msg_len
        }
    }

    impl<'a, 'b, 'iov, 'ctrl, M> Default for MmsgHdrStore<'a, 'b, 'iov, 'ctrl, M> {
        fn default() -> Self {
            Self::new()
        }
    }

    impl<'a, 'b, 'iov, 'ctrl> MmsgHdrStore<'a, 'b, 'iov, 'ctrl, Const> {
        /// Set target address.
        pub const fn with_addr(mut self, addr: &'a SockAddrStore) -> Self {
            self.store.msg_hdr.msg_name = addr.0.as_ptr() as *mut _;
            self.store.msg_hdr.msg_namelen = addr.0.len() as _;
            self
        }

        /// Set data to send.
        pub const fn with_iovec(mut self, iov: &'iov [IoSlice<'b>]) -> Self {
            self.store.msg_hdr.msg_iov = ptr::from_ref(iov) as *mut _;
            self.store.msg_hdr.msg_iovlen = iov.len() as _;
            self
        }
    }

    impl<'a, 'b, 'iov, 'ctrl> MmsgHdrStore<'a, 'b, 'iov, 'ctrl, Mutable> {
        /// Set storage to accommodate peer address.
        pub fn with_addr(mut self, addr: &'a mut SockAddrStore) -> Self {
            self.store.msg_hdr.msg_namelen = addr.0.len() as _;
            // The layout of SockAddr is private. Locate its storage with
            // as_ptr, then derive the writable pointer from the unique borrow.
            let offset = addr.0.as_ptr().addr() - ptr::from_ref(&addr.0).addr();
            self.store.msg_hdr.msg_name = ptr::from_mut(&mut addr.0).cast::<u8>().wrapping_add(offset).cast();
            self
        }

        /// Set storage to receive data.
        pub fn with_iovec(mut self, iov: &'iov mut [IoSliceMut<'b>]) -> Self {
            self.store.msg_hdr.msg_iov = ptr::from_mut(iov) as *mut _;
            self.store.msg_hdr.msg_iovlen = iov.len() as _;
            self
        }

        /// Set the receive buffers, which may point to uninitialized storage.
        ///
        /// # Safety
        /// Each iovec must point to valid, exclusively writable storage that
        /// outlives this header. Use the header only for receiving, without
        /// calling its slice accessors.
        pub unsafe fn with_raw_iovec(mut self, iov: &'iov mut [libc::iovec]) -> Self {
            self.store.msg_hdr.msg_iov = iov.as_mut_ptr();
            self.store.msg_hdr.msg_iovlen = iov.len() as _;
            self
        }
    }

    /// Represent [`libc::sockaddr_storage`].
    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    #[repr(C)]
    pub struct SockAddrStore(pub(crate) SockAddr);

    impl SockAddrStore {
        /// New zeroed storage.
        pub fn new() -> Self {
            let store = SockAddrStorage::zeroed();
            let sizeof = store.size_of();
            Self(unsafe { SockAddr::new(store, sizeof) })
        }
    }

    impl Default for SockAddrStore {
        fn default() -> Self {
            Self::new()
        }
    }

    impl<T> From<T> for SockAddrStore
    where
        SockAddr: From<T>,
    {
        fn from(addr: T) -> Self {
            Self(addr.into())
        }
    }

    impl From<SockAddrStore> for SocketAddr {
        fn from(store: SockAddrStore) -> Self {
            store.0.as_socket().unwrap()
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn receive_address_pointer_allows_writing_ipv4_and_ipv6() {
            for peer in ["127.0.0.1:0", "[::1]:0"] {
                let peer: SocketAddr = peer.parse().unwrap();
                let source = SockAddr::from(peer);
                let mut destination = SockAddrStore::new();
                let header = MmsgHdrStore::<Mutable>::new().with_addr(&mut destination);
                assert!(header.store.msg_hdr.msg_namelen >= source.len());
                // SAFETY: Both addresses have live, nonoverlapping storage,
                // and the destination capacity was checked above.
                unsafe {
                    ptr::copy_nonoverlapping(
                        source.as_ptr().cast::<u8>(),
                        header.store.msg_hdr.msg_name.cast::<u8>(),
                        source.len() as usize,
                    );
                }
                assert_eq!(SocketAddr::from(destination), peer);
            }
        }
    }
}
