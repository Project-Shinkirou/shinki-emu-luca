//! Bounded cache of decoded images.
//!
//! Decoding is the expensive step of the presentation path: a 1920x1080 entry
//! costs an LZW pass and an RGBA expansion, so a scene that redraws the same
//! background every frame has to reuse a decode it already paid for. The bound
//! is capacity in bytes rather than entry count, because entries differ by
//! three orders of magnitude between a parts overlay and a 6144x7680 atlas.
//!
//! The key carries a scale factor even though no codec scales yet: the
//! presentation layer will ask for the same entry at several sizes, and those
//! are separate decodes rather than a second lookup in this table.

use std::collections::HashMap;
use std::sync::Arc;

use super::Image;

/// Pixel bytes the cache keeps when a caller does not state a bound.
///
/// The largest CG in the reference work is 1920x1080, so 256 MiB holds about
/// thirty of them: enough for a scene plus its transitions, while a peak
/// growth bound of 512 MiB still leaves room for the decode buffers that exist
/// beside the cache.
pub const DEFAULT_CAPACITY_BYTES: usize = 256 << 20;

/// Identity of one decoded image.
///
/// `package` and `entry` are the position inside the resource index, not the
/// name: two aliases of the same entry share one slot. `scale` is a percentage
/// so a future downscaled request cannot collide with the full-size decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ImageKey {
    package: u32,
    entry: u32,
    scale: u16,
}

impl ImageKey {
    /// Scale of an unscaled decode, in percent.
    pub const FULL: u16 = 100;

    pub fn new(package: u32, entry: u32, scale: u16) -> Self {
        Self {
            package,
            entry,
            scale,
        }
    }

    pub fn package(self) -> u32 {
        self.package
    }

    pub fn entry(self) -> u32 {
        self.entry
    }

    pub fn scale(self) -> u16 {
        self.scale
    }
}

/// Counters that describe what the cache did, for diagnostics and tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    /// Images skipped because they do not fit the capacity on their own.
    pub oversized: u64,
}

struct Slot {
    image: Arc<Image>,
    bytes: usize,
    used: u64,
}

/// Least-recently-used cache of decoded images, bounded by pixel bytes.
///
/// Only the pixel buffer is counted. The fixed per-entry overhead is tens of
/// bytes, which is irrelevant against entries that hold megabytes of RGBA, and
/// charging it would make the capacity mean something other than the data the
/// bound is meant to limit.
pub struct ImageCache {
    capacity: usize,
    used_bytes: usize,
    tick: u64,
    slots: HashMap<ImageKey, Slot>,
    stats: CacheStats,
}

impl ImageCache {
    pub fn new(capacity_bytes: usize) -> Self {
        Self {
            capacity: capacity_bytes,
            used_bytes: 0,
            tick: 0,
            slots: HashMap::new(),
            stats: CacheStats::default(),
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Pixel bytes currently retained.
    pub fn used_bytes(&self) -> usize {
        self.used_bytes
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub fn stats(&self) -> CacheStats {
        self.stats
    }

    /// Look one image up and mark it as recently used.
    pub fn get(&mut self, key: ImageKey) -> Option<Arc<Image>> {
        self.tick += 1;
        match self.slots.get_mut(&key) {
            Some(slot) => {
                slot.used = self.tick;
                self.stats.hits += 1;
                Some(Arc::clone(&slot.image))
            }
            None => {
                self.stats.misses += 1;
                None
            }
        }
    }

    /// Store an image and hand it back, evicting the least recently used slots
    /// until it fits. An image larger than the whole capacity is returned but
    /// not retained, so one atlas cannot flush the working set and then sit
    /// there alone.
    pub fn insert(&mut self, key: ImageKey, image: Image) -> Arc<Image> {
        let image = Arc::new(image);
        let bytes = image.pixels.len();

        if let Some(replaced) = self.slots.remove(&key) {
            self.used_bytes -= replaced.bytes;
        }

        if bytes == 0 || bytes > self.capacity {
            self.stats.oversized += 1;
            return image;
        }

        while self.used_bytes + bytes > self.capacity {
            let victim = self
                .slots
                .iter()
                .min_by_key(|(_, slot)| slot.used)
                .map(|(key, _)| *key);
            let Some(victim) = victim else {
                break;
            };
            if let Some(evicted) = self.slots.remove(&victim) {
                self.used_bytes -= evicted.bytes;
                self.stats.evictions += 1;
            }
        }

        self.tick += 1;
        self.used_bytes += bytes;
        self.slots.insert(
            key,
            Slot {
                image: Arc::clone(&image),
                bytes,
                used: self.tick,
            },
        );
        image
    }

    pub fn clear(&mut self) {
        self.slots.clear();
        self.used_bytes = 0;
        self.stats = CacheStats::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One row of `pixels` RGBA pixels, so the retained size is `pixels * 4`.
    fn image(fill: u8, pixels: usize) -> Image {
        Image {
            width: pixels as u32,
            height: 1,
            pixels: vec![fill; pixels * 4],
            anchor: [0, 0],
            canvas: None,
        }
    }

    fn key(package: u32, entry: u32) -> ImageKey {
        ImageKey::new(package, entry, ImageKey::FULL)
    }

    #[test]
    fn cache_evicts_under_capacity() {
        let mut cache = ImageCache::new(64);
        cache.insert(key(0, 0), image(1, 8));
        cache.insert(key(0, 1), image(2, 8));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.used_bytes(), 64);

        cache.insert(key(0, 2), image(3, 8));
        assert_eq!(cache.len(), 2, "the third image does not grow the table");
        assert_eq!(cache.used_bytes(), 64, "retained bytes stay at the capacity");
        assert!(cache.get(key(0, 0)).is_none(), "the oldest slot was evicted");
        assert!(cache.get(key(0, 1)).is_some());
        assert!(cache.get(key(0, 2)).is_some());
        assert_eq!(cache.stats().evictions, 1);
    }

    #[test]
    fn hits_refresh_the_eviction_order() {
        let mut cache = ImageCache::new(64);
        cache.insert(key(0, 0), image(1, 8));
        cache.insert(key(0, 1), image(2, 8));

        assert!(cache.get(key(0, 0)).is_some(), "touching 0 makes 1 oldest");
        cache.insert(key(0, 2), image(3, 8));
        assert!(cache.get(key(0, 1)).is_none());
        assert!(cache.get(key(0, 0)).is_some());
        assert_eq!(cache.stats().hits, 2);
        assert_eq!(cache.stats().misses, 1);
    }

    #[test]
    fn images_larger_than_the_capacity_are_not_retained() {
        let mut cache = ImageCache::new(16);
        let returned = cache.insert(key(1, 0), image(1, 8));
        assert_eq!(returned.pixels.len(), 32, "the caller still gets the image");
        assert!(cache.is_empty());
        assert_eq!(cache.stats().oversized, 1);
    }

    #[test]
    fn an_empty_image_does_not_grow_the_table() {
        let mut cache = ImageCache::new(0);
        cache.insert(
            key(0, 0),
            Image {
                width: 0,
                height: 0,
                pixels: Vec::new(),
                anchor: [0, 0],
                canvas: None,
            },
        );
        assert!(cache.is_empty());
        assert_eq!(cache.stats().oversized, 1);
    }

    #[test]
    fn scale_is_part_of_the_key() {
        let mut cache = ImageCache::new(1024);
        cache.insert(ImageKey::new(0, 0, ImageKey::FULL), image(1, 8));
        assert!(cache.get(ImageKey::new(0, 0, 50)).is_none());
        assert!(cache.get(ImageKey::new(0, 0, ImageKey::FULL)).is_some());
    }

    #[test]
    fn reinserting_a_key_keeps_the_byte_count_honest() {
        let mut cache = ImageCache::new(64);
        cache.insert(key(0, 0), image(1, 8));
        cache.insert(key(0, 0), image(2, 4));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.used_bytes(), 16);
        assert_eq!(cache.get(key(0, 0)).expect("slot").pixels.len(), 16);
    }
}
