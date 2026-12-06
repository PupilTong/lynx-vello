//! macOS: `ImageIO` and `CoreGraphics`, the decoder every Apple image view uses.
//!
//! `CGImageSourceCreateThumbnailAtIndex` with a maximum pixel size decodes a
//! downsampled image directly — for JPEG, at a reduced DCT scale — which is
//! what makes a large photo shown small cost its shown size. The result is
//! drawn once into an RGBA bitmap context, which is how `CoreGraphics` hands
//! pixels out; that context is premultiplied, and the bitmap says so.
//!
//! An animated GIF, APNG or WebP is decoded frame by frame through the same
//! call at the frame's index ([`decode_frame`]): `ImageIO` hands back the
//! whole canvas as it is shown at that frame, earlier frames' disposal and
//! blending applied. What the frames are ([`frames`]) is read from the
//! properties without decoding a pixel: the count, each frame's
//! `UnclampedDelayTime` (the delay the file states; `DelayTime` is `ImageIO`'s
//! own clamped reading, which this crate does not use, since the clamp is
//! `vant`'s), and the container's `LoopCount`, which `ImageIO` answers as
//! the number of plays with zero for forever for all three formats — for a
//! GIF it is the NETSCAPE repeat count plus one, and one without the
//! extension, which is how browsers read a GIF too.
//!
//! Reached through raw FFI declarations against the system frameworks
//! rather than a binding crate: the handful of C entry points used here
//! are stable, and declaring them costs less than a dependency.

#![expect(
    unsafe_code,
    reason = "system frameworks are reached only through FFI; every call site states the \
              invariant it relies on"
)]

use std::ffi::c_void;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use vant::image::animation::{ImageFrames, Loops};

use super::{Bitmap, DecodeError, target_size};
use crate::image_header::ImageHeader;
use crate::mime::ImageFormat;

type CFTypeRef = *const c_void;
type CFIndex = isize;
type CGContextRef = *mut c_void;

#[repr(C)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

type CFAllocatorRetainCallBack = Option<unsafe extern "C" fn(info: *const c_void) -> *const c_void>;
type CFAllocatorReleaseCallBack = Option<unsafe extern "C" fn(info: *const c_void)>;
type CFAllocatorCopyDescriptionCallBack =
    Option<unsafe extern "C" fn(info: *const c_void) -> CFTypeRef>;
type CFAllocatorAllocateCallBack = Option<
    unsafe extern "C" fn(alloc_size: CFIndex, hint: usize, info: *mut c_void) -> *mut c_void,
>;
type CFAllocatorReallocateCallBack = Option<
    unsafe extern "C" fn(
        ptr: *mut c_void,
        newsize: CFIndex,
        hint: usize,
        info: *mut c_void,
    ) -> *mut c_void,
>;
type CFAllocatorDeallocateCallBack =
    Option<unsafe extern "C" fn(ptr: *mut c_void, info: *mut c_void)>;
type CFAllocatorPreferredSizeCallBack =
    Option<unsafe extern "C" fn(size: CFIndex, hint: usize, info: *mut c_void) -> CFIndex>;

#[repr(C)]
struct CFAllocatorContext {
    version: CFIndex,
    info: *mut c_void,
    retain: CFAllocatorRetainCallBack,
    release: CFAllocatorReleaseCallBack,
    copy_description: CFAllocatorCopyDescriptionCallBack,
    allocate: CFAllocatorAllocateCallBack,
    reallocate: CFAllocatorReallocateCallBack,
    deallocate: CFAllocatorDeallocateCallBack,
    preferred_size: CFAllocatorPreferredSizeCallBack,
}

#[repr(C)]
struct CFDictionaryCallBacks {
    version: CFIndex,
    retain: *const c_void,
    release: *const c_void,
    copy_description: *const c_void,
    equal: *const c_void,
    hash: *const c_void,
}

const K_CF_NUMBER_SINT32_TYPE: CFIndex = 3;
const K_CF_NUMBER_SINT64_TYPE: CFIndex = 4;
const K_CF_NUMBER_FLOAT64_TYPE: CFIndex = 6;
const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const RGBA_PREMULTIPLIED: u32 = 1 | (4 << 12);

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeDictionaryKeyCallBacks: CFDictionaryCallBacks;
    static kCFTypeDictionaryValueCallBacks: CFDictionaryCallBacks;
    static kCFBooleanTrue: CFTypeRef;
    fn CFAllocatorCreate(allocator: CFTypeRef, context: *mut CFAllocatorContext) -> CFTypeRef;
    fn CFDataCreate(allocator: CFTypeRef, bytes: *const u8, length: CFIndex) -> CFTypeRef;
    fn CFDataCreateWithBytesNoCopy(
        allocator: CFTypeRef,
        bytes: *const u8,
        length: CFIndex,
        bytes_deallocator: CFTypeRef,
    ) -> CFTypeRef;
    #[cfg(test)]
    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
    fn CFDictionaryCreate(
        allocator: CFTypeRef,
        keys: *const CFTypeRef,
        values: *const CFTypeRef,
        num_values: CFIndex,
        key_callbacks: *const CFDictionaryCallBacks,
        value_callbacks: *const CFDictionaryCallBacks,
    ) -> CFTypeRef;
    fn CFDictionaryGetValue(dictionary: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
    fn CFNumberCreate(
        allocator: CFTypeRef,
        number_type: CFIndex,
        value: *const c_void,
    ) -> CFTypeRef;
    fn CFNumberGetValue(number: CFTypeRef, number_type: CFIndex, value: *mut c_void) -> u8;
    fn CFStringCreateWithCString(
        allocator: CFTypeRef,
        string: *const std::ffi::c_char,
        encoding: u32,
    ) -> CFTypeRef;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGImageGetWidth(image: CFTypeRef) -> usize;
    fn CGImageGetHeight(image: CFTypeRef) -> usize;
    fn CGImageRelease(image: CFTypeRef);
    fn CGColorSpaceCreateDeviceRGB() -> CFTypeRef;
    fn CGColorSpaceRelease(space: CFTypeRef);
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: CFTypeRef,
        bitmap_info: u32,
    ) -> CGContextRef;
    fn CGContextDrawImage(context: CGContextRef, rect: CGRect, image: CFTypeRef);
    fn CGContextRelease(context: CGContextRef);
}

#[link(name = "ImageIO", kind = "framework")]
unsafe extern "C" {
    static kCGImageSourceThumbnailMaxPixelSize: CFTypeRef;
    static kCGImageSourceCreateThumbnailFromImageAlways: CFTypeRef;
    static kCGImageSourceCreateThumbnailWithTransform: CFTypeRef;
    static kCGImagePropertyPixelWidth: CFTypeRef;
    static kCGImagePropertyPixelHeight: CFTypeRef;
    static kCGImagePropertyOrientation: CFTypeRef;
    fn CGImageSourceCreateWithData(data: CFTypeRef, options: CFTypeRef) -> CFTypeRef;
    fn CGImageSourceGetCount(source: CFTypeRef) -> usize;
    fn CGImageSourceCopyProperties(source: CFTypeRef, options: CFTypeRef) -> CFTypeRef;
    fn CGImageSourceCopyPropertiesAtIndex(
        source: CFTypeRef,
        index: usize,
        options: CFTypeRef,
    ) -> CFTypeRef;
    fn CGImageSourceCreateThumbnailAtIndex(
        source: CFTypeRef,
        index: usize,
        options: CFTypeRef,
    ) -> CFTypeRef;
}

struct Owned(CFTypeRef);

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: this struct owns exactly one reference (a `Create` or
            // `Copy` result) to a live CF object.
            unsafe { CFRelease(self.0) };
        }
    }
}

fn number_property(properties: CFTypeRef, key: CFTypeRef) -> Option<i64> {
    // SAFETY: `properties` is a live dictionary; the value under an ImageIO
    // pixel-size or orientation key is a CFNumber, which
    // `CFNumberGetValue` converts to a 64-bit integer.
    unsafe {
        let value = CFDictionaryGetValue(properties, key);
        if value.is_null() {
            return None;
        }
        let mut number: i64 = 0;
        (CFNumberGetValue(
            value,
            K_CF_NUMBER_SINT64_TYPE,
            (&raw mut number).cast::<c_void>(),
        ) != 0)
            .then_some(number)
    }
}

fn float_property(properties: CFTypeRef, key: CFTypeRef) -> Option<f64> {
    // SAFETY: `properties` is a live dictionary; a delay is a CFNumber,
    // which `CFNumberGetValue` converts to a double.
    unsafe {
        let value = CFDictionaryGetValue(properties, key);
        if value.is_null() {
            return None;
        }
        let mut number: f64 = 0.0;
        (CFNumberGetValue(
            value,
            K_CF_NUMBER_FLOAT64_TYPE,
            (&raw mut number).cast::<c_void>(),
        ) != 0)
            .then_some(number)
    }
}

fn cf_string(text: &std::ffi::CStr) -> Owned {
    // SAFETY: `text` is NUL-terminated UTF-8, which the call copies.
    Owned(unsafe {
        CFStringCreateWithCString(std::ptr::null(), text.as_ptr(), K_CF_STRING_ENCODING_UTF8)
    })
}

const FORMAT_DICTIONARIES: [&std::ffi::CStr; 3] = [c"{GIF}", c"{PNG}", c"{WebP}"];

pub(crate) fn decode(
    bytes: &[u8],
    header: Option<ImageHeader>,
    max: (u32, u32),
) -> Result<Bitmap, DecodeError> {
    decode_from(&ImageSource::open(bytes)?, header, 0, max)
}

pub(crate) fn frames(bytes: &[u8]) -> Result<ImageFrames, DecodeError> {
    if let Some(source) = Opened::find_borrowed(bytes) {
        let source = source.lock().unwrap_or_else(PoisonError::into_inner);
        return frames_from(&source);
    }
    frames_from(&ImageSource::open(bytes)?)
}

pub(crate) fn decode_and_frames(
    bytes: &Bytes,
    format: ImageFormat,
    header: Option<ImageHeader>,
    max: (u32, u32),
) -> Result<(Bitmap, Option<ImageFrames>), DecodeError> {
    if !format.may_animate() {
        let source = ImageSource::open_owned(bytes.clone())?;
        return Ok((decode_from(&source, header, 0, max)?, None));
    }
    if let Some(source) = Opened::find(bytes) {
        let source = source.lock().unwrap_or_else(PoisonError::into_inner);
        let bitmap = decode_from(&source, header, 0, max)?;
        let frames = frames_from(&source).ok().filter(ImageFrames::is_animated);
        return Ok((bitmap, frames));
    }
    let source = ImageSource::open_owned(bytes.clone())?;
    let bitmap = decode_from(&source, header, 0, max)?;
    let frames = frames_from(&source).ok().filter(ImageFrames::is_animated);
    if frames.is_some() {
        Opened::insert_source(bytes.clone(), source);
    }
    Ok((bitmap, frames))
}

fn frames_from(source: &ImageSource) -> Result<ImageFrames, DecodeError> {
    // SAFETY: the source is live.
    let count = unsafe { CGImageSourceGetCount(source.source.0) };
    if count <= 1 {
        return Ok(ImageFrames::still());
    }
    let keys: Vec<Owned> = FORMAT_DICTIONARIES
        .iter()
        .map(|key| cf_string(key))
        .collect();
    let (unclamped, clamped, loop_count) = (
        cf_string(c"UnclampedDelayTime"),
        cf_string(c"DelayTime"),
        cf_string(c"LoopCount"),
    );
    if keys
        .iter()
        .chain([&unclamped, &clamped, &loop_count])
        .any(|key| key.0.is_null())
    {
        return Err(DecodeError::Malformed(
            "CFStringCreateWithCString failed".to_owned(),
        ));
    }
    let format = |properties: CFTypeRef| {
        keys.iter().find_map(|key| {
            // SAFETY: a live dictionary and a live key; the value is
            // borrowed from the dictionary.
            let value = unsafe { CFDictionaryGetValue(properties, key.0) };
            (!value.is_null()).then_some(value)
        })
    };
    // SAFETY: the source is live; a null dictionary is handled.
    let container =
        Owned(unsafe { CGImageSourceCopyProperties(source.source.0, std::ptr::null()) });
    let loops = (!container.0.is_null())
        .then(|| format(container.0))
        .flatten()
        .and_then(|dictionary| number_property(dictionary, loop_count.0))
        .map_or(Loops::ONCE, |plays| {
            Loops::from_plays(u32::try_from(plays.max(0)).unwrap_or(u32::MAX))
        });
    let delays = (0..count)
        .map(|index| {
            // SAFETY: the source is live and `index` is below its count; a
            // null dictionary is handled.
            let properties = Owned(unsafe {
                CGImageSourceCopyPropertiesAtIndex(source.source.0, index, std::ptr::null())
            });
            let seconds = (!properties.0.is_null())
                .then(|| format(properties.0))
                .flatten()
                .and_then(|dictionary| {
                    float_property(dictionary, unclamped.0)
                        .or_else(|| float_property(dictionary, clamped.0))
                })
                .unwrap_or(0.0);
            if seconds.is_finite() && seconds > 0.0 {
                Duration::try_from_secs_f64(seconds).unwrap_or(Duration::ZERO)
            } else {
                Duration::ZERO
            }
        })
        .collect();
    Ok(ImageFrames::new(delays, loops))
}

pub(crate) fn decode_frame(
    bytes: &Bytes,
    header: Option<ImageHeader>,
    index: usize,
    max: (u32, u32),
) -> Result<Bitmap, DecodeError> {
    let source = Opened::source(bytes)?;
    let source = source.lock().unwrap_or_else(PoisonError::into_inner);
    decode_from(&source, header, index, max)
}

pub(crate) fn forget_frames(bytes: &Bytes) {
    Opened::forget(bytes);
}

const OPEN_ANIMATIONS: usize = 16;
const OPEN_ANIMATION_BYTES: usize = 16 * 1024 * 1024;

static OPENED: Mutex<Vec<Opened>> = Mutex::new(Vec::new());

struct Opened {
    bytes: Bytes,
    source: Arc<Mutex<ImageSource>>,
    used: u64,
}

impl Opened {
    fn next_use() -> u64 {
        static LOOKUPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        LOOKUPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    fn is(&self, bytes: &[u8]) -> bool {
        self.bytes.as_ptr() == bytes.as_ptr() && self.bytes.len() == bytes.len()
    }

    fn find_borrowed(bytes: &[u8]) -> Option<Arc<Mutex<ImageSource>>> {
        let used = Self::next_use();
        let mut opened = OPENED.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = opened.iter_mut().find(|entry| entry.is(bytes))?;
        entry.used = used;
        Some(Arc::clone(&entry.source))
    }

    fn find(bytes: &Bytes) -> Option<Arc<Mutex<ImageSource>>> {
        Self::find_borrowed(bytes)
    }

    fn insert_source(bytes: Bytes, source: ImageSource) -> Arc<Mutex<ImageSource>> {
        Self::insert_source_with_limits(bytes, source, OPEN_ANIMATIONS, OPEN_ANIMATION_BYTES)
    }

    fn insert_source_with_limits(
        bytes: Bytes,
        source: ImageSource,
        max_entries: usize,
        max_bytes: usize,
    ) -> Arc<Mutex<ImageSource>> {
        let used = Self::next_use();
        let source = Arc::new(Mutex::new(source));
        let mut opened = OPENED.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = opened.iter_mut().find(|entry| entry.is(&bytes)) {
            entry.used = used;
            return Arc::clone(&entry.source);
        }
        let mut total_bytes: usize = opened.iter().map(|entry| entry.bytes.len()).sum();
        while opened.len() >= max_entries
            || (!opened.is_empty() && total_bytes.saturating_add(bytes.len()) > max_bytes)
        {
            let Some(oldest) = opened
                .iter()
                .enumerate()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(index, _)| index)
            else {
                break;
            };
            total_bytes -= opened[oldest].bytes.len();
            opened.swap_remove(oldest);
        }
        opened.push(Self {
            bytes,
            source: Arc::clone(&source),
            used,
        });
        source
    }

    fn source(bytes: &Bytes) -> Result<Arc<Mutex<ImageSource>>, DecodeError> {
        if let Some(existing) = Self::find(bytes) {
            return Ok(existing);
        }
        let source = ImageSource::open_owned(bytes.clone())?;
        Ok(Self::insert_source(bytes.clone(), source))
    }

    fn forget(bytes: &Bytes) {
        OPENED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|entry| !entry.is(bytes));
    }

    #[cfg(test)]
    fn is_open(bytes: &Bytes) -> bool {
        OPENED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|entry| entry.is(bytes))
    }
}

fn decode_from(
    source: &ImageSource,
    header: Option<ImageHeader>,
    index: usize,
    max: (u32, u32),
) -> Result<Bitmap, DecodeError> {
    // SAFETY: the source is live.
    if index >= unsafe { CGImageSourceGetCount(source.source.0) } {
        return Err(DecodeError::Malformed(format!(
            "the image has no frame {index}"
        )));
    }
    let (source_width, source_height) = source.intrinsic_size(header);
    let image = source.thumbnail(index, max_pixel_for((source_width, source_height), max))?;
    let (width, height) = image.size()?;
    let rgba = render_rgba(&image, width, height)?;
    Ok(Bitmap {
        width,
        height,
        source_width: if source_width == 0 {
            width
        } else {
            source_width
        },
        source_height: if source_height == 0 {
            height
        } else {
            source_height
        },
        premultiplied: true,
        rgba,
    })
}

fn max_pixel_for(source: (u32, u32), max: (u32, u32)) -> i32 {
    let longest = if source.0 == 0 || source.1 == 0 {
        max.0.max(max.1)
    } else {
        let (width, height) = target_size(source.0, source.1, max);
        width.max(height)
    };
    i32::try_from(longest).unwrap_or(i32::MAX)
}

unsafe extern "C" fn drop_bytes_deallocator(_ptr: *mut c_void, info: *mut c_void) {
    if !info.is_null() {
        // SAFETY: `info` came from `Box::into_raw(Box::new(bytes))` in
        // `bytes_cf_data` and is passed to `deallocate` once when `CFData`
        // drops its backing buffer.
        drop(unsafe { Box::from_raw(info.cast::<Bytes>()) });
    }
}

fn bytes_cf_data(bytes: Bytes) -> Result<Owned, DecodeError> {
    if bytes.is_empty() {
        return Err(DecodeError::Malformed("the image has no frames".to_owned()));
    }
    let length = CFIndex::try_from(bytes.len()).map_err(|_| {
        DecodeError::Malformed("the image is larger than CFData can hold".to_owned())
    })?;
    let boxed = Box::new(bytes);
    let ptr = boxed.as_ptr();
    let info = Box::into_raw(boxed);
    let mut context = CFAllocatorContext {
        version: 0,
        info: info.cast::<c_void>(),
        retain: None,
        release: None,
        copy_description: None,
        allocate: None,
        reallocate: None,
        deallocate: Some(drop_bytes_deallocator),
        preferred_size: None,
    };
    // SAFETY: `context` lives across `CFAllocatorCreate`, which copies it;
    // `info` is an owned `Box<Bytes>` freed on failure or in `deallocate`.
    let allocator = Owned(unsafe { CFAllocatorCreate(std::ptr::null(), &raw mut context) });
    if allocator.0.is_null() {
        // SAFETY: `CFAllocatorCreate` returned null, so `deallocate` will never run.
        drop(unsafe { Box::from_raw(info) });
        return Err(DecodeError::Malformed(
            "CFAllocatorCreate failed".to_owned(),
        ));
    }
    // SAFETY: `ptr` points to `length` bytes owned by the `Bytes` inside
    // `info`, which `allocator` keeps live until `CFData`'s retain count hits zero.
    let data =
        Owned(unsafe { CFDataCreateWithBytesNoCopy(std::ptr::null(), ptr, length, allocator.0) });
    if data.0.is_null() {
        // SAFETY: `CFDataCreateWithBytesNoCopy` returned null without creating
        // a `CFData`, so `deallocate` will not run for `info`.
        drop(unsafe { Box::from_raw(info) });
        return Err(DecodeError::Malformed(
            "CFDataCreateWithBytesNoCopy failed".to_owned(),
        ));
    }
    Ok(data)
}

struct ImageSource {
    source: Owned,
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "keeps the CFData alive for ImageIO")
    )]
    data: Owned,
}

// SAFETY: a `CoreFoundation` object's reference count is atomic, so the
// source and its data (including any `Box<Bytes>` dropped by its custom
// `CFAllocator`) may be released on any thread; `Bytes` is `Send + Sync`;
// and an `ImageIO` source is used from one thread at a time: by the decode
// that opened it, or behind the per-entry mutex of `Opened`.
unsafe impl Send for ImageSource {}

impl ImageSource {
    fn open(bytes: &[u8]) -> Result<Self, DecodeError> {
        if bytes.is_empty() {
            return Err(DecodeError::Malformed("the image has no frames".to_owned()));
        }
        let length = CFIndex::try_from(bytes.len()).map_err(|_| {
            DecodeError::Malformed("the image is larger than CFData can hold".to_owned())
        })?;
        // SAFETY: `CFDataCreate` copies `length` bytes readable at the pointer.
        let data = Owned(unsafe { CFDataCreate(std::ptr::null(), bytes.as_ptr(), length) });
        if data.0.is_null() {
            return Err(DecodeError::Malformed("CFDataCreate failed".to_owned()));
        }
        Self::from_data(data)
    }

    fn open_owned(bytes: Bytes) -> Result<Self, DecodeError> {
        Self::from_data(bytes_cf_data(bytes)?)
    }

    fn from_data(data: Owned) -> Result<Self, DecodeError> {
        // SAFETY: the data object is live; a null source means `ImageIO` does
        // not recognise the container at all.
        let source = Owned(unsafe { CGImageSourceCreateWithData(data.0, std::ptr::null()) });
        if source.0.is_null() {
            return Err(DecodeError::Unsupported(
                "ImageIO does not recognise this image".to_owned(),
            ));
        }
        // SAFETY: the source is live.
        if unsafe { CGImageSourceGetCount(source.0) } == 0 {
            return Err(DecodeError::Malformed("the image has no frames".to_owned()));
        }
        Ok(Self { source, data })
    }

    fn intrinsic_size(&self, header: Option<ImageHeader>) -> (u32, u32) {
        let fallback = header.map_or((0, 0), |header| (header.width, header.height));
        // SAFETY: the source is live; a null dictionary is handled.
        let properties = Owned(unsafe {
            CGImageSourceCopyPropertiesAtIndex(self.source.0, 0, std::ptr::null())
        });
        if properties.0.is_null() {
            return fallback;
        }
        // SAFETY: reading framework-exported constant keys from a live
        // dictionary.
        let (width, height, orientation) = unsafe {
            (
                number_property(properties.0, kCGImagePropertyPixelWidth),
                number_property(properties.0, kCGImagePropertyPixelHeight),
                number_property(properties.0, kCGImagePropertyOrientation).unwrap_or(1),
            )
        };
        let axis = |value: Option<i64>| value.and_then(|value| u32::try_from(value).ok());
        let (Some(width), Some(height)) = (axis(width), axis(height)) else {
            return fallback;
        };
        if width == 0 || height == 0 {
            return fallback;
        }
        if (5..=8).contains(&orientation) {
            (height, width)
        } else {
            (width, height)
        }
    }

    fn thumbnail(&self, index: usize, max_pixel: i32) -> Result<CgImage, DecodeError> {
        // SAFETY: `CFNumberCreate` copies the 32-bit integer at the pointer.
        let max_pixel_number = Owned(unsafe {
            CFNumberCreate(
                std::ptr::null(),
                K_CF_NUMBER_SINT32_TYPE,
                (&raw const max_pixel).cast::<c_void>(),
            )
        });
        if max_pixel_number.0.is_null() {
            return Err(DecodeError::Malformed("CFNumberCreate failed".to_owned()));
        }
        // SAFETY: the keys and `kCFBooleanTrue` are framework-exported
        // constants, the arrays are three live values each, and the CFType
        // callbacks retain them for the dictionary's life.
        let options = unsafe {
            let keys: [CFTypeRef; 3] = [
                kCGImageSourceThumbnailMaxPixelSize,
                kCGImageSourceCreateThumbnailFromImageAlways,
                kCGImageSourceCreateThumbnailWithTransform,
            ];
            let values: [CFTypeRef; 3] = [max_pixel_number.0, kCFBooleanTrue, kCFBooleanTrue];
            Owned(CFDictionaryCreate(
                std::ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                3,
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            ))
        };
        if options.0.is_null() {
            return Err(DecodeError::Malformed(
                "CFDictionaryCreate failed".to_owned(),
            ));
        }
        // SAFETY: the source and options are live; a null image is a decode
        // failure.
        let image = unsafe { CGImageSourceCreateThumbnailAtIndex(self.source.0, index, options.0) };
        if image.is_null() {
            return Err(DecodeError::Malformed(
                "ImageIO could not decode the image".to_owned(),
            ));
        }
        Ok(CgImage(image))
    }
}

fn render_rgba(image: &CgImage, width: u32, height: u32) -> Result<Vec<u8>, DecodeError> {
    let too_large = || DecodeError::Malformed("the image is too large".to_owned());
    let columns = usize::try_from(width).map_err(|_| too_large())?;
    let rows = usize::try_from(height).map_err(|_| too_large())?;
    let stride = columns.checked_mul(4).ok_or_else(too_large)?;
    let mut rgba = vec![0_u8; stride.checked_mul(rows).ok_or_else(too_large)?];
    // SAFETY: the bitmap context draws into `rgba`, which is exactly
    // `stride * rows` bytes and outlives the context; the colour space and
    // context are released after the draw.
    unsafe {
        let space = CGColorSpaceCreateDeviceRGB();
        let context = CGBitmapContextCreate(
            rgba.as_mut_ptr().cast::<c_void>(),
            columns,
            rows,
            8,
            stride,
            space,
            RGBA_PREMULTIPLIED,
        );
        if context.is_null() {
            CGColorSpaceRelease(space);
            return Err(DecodeError::Malformed(
                "CGBitmapContextCreate failed".to_owned(),
            ));
        }
        CGContextDrawImage(
            context,
            CGRect {
                origin: CGPoint { x: 0.0, y: 0.0 },
                size: CGSize {
                    width: f64::from(width),
                    height: f64::from(height),
                },
            },
            image.0,
        );
        CGContextRelease(context);
        CGColorSpaceRelease(space);
    }
    Ok(rgba)
}

struct CgImage(CFTypeRef);

impl CgImage {
    fn size(&self) -> Result<(u32, u32), DecodeError> {
        // SAFETY: accessors on a live image.
        let (width, height) = unsafe { (CGImageGetWidth(self.0), CGImageGetHeight(self.0)) };
        let width = u32::try_from(width)
            .map_err(|_| DecodeError::Malformed("the image is too wide".to_owned()))?;
        let height = u32::try_from(height)
            .map_err(|_| DecodeError::Malformed("the image is too tall".to_owned()))?;
        if width == 0 || height == 0 {
            return Err(DecodeError::Malformed(
                "the decoded image is empty".to_owned(),
            ));
        }
        Ok((width, height))
    }
}

impl Drop for CgImage {
    fn drop(&mut self) {
        // SAFETY: this struct owns the one reference `Create` returned.
        unsafe { CGImageRelease(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};

    use bytes::Bytes;

    use super::{
        CFRelease, CFRetain, ImageSource, OPEN_ANIMATIONS, Opened, bytes_cf_data, decode,
        decode_and_frames, decode_frame, decode_from, forget_frames, frames,
    };
    use crate::mime::ImageFormat;

    static TEST_CACHE_LOCK: Mutex<()> = Mutex::new(());

    struct TrackedOwner {
        bytes: Vec<u8>,
        dropped: Arc<AtomicBool>,
    }

    impl AsRef<[u8]> for TrackedOwner {
        fn as_ref(&self) -> &[u8] {
            &self.bytes
        }
    }

    impl Drop for TrackedOwner {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Release);
        }
    }

    fn tracked_bytes(raw: &[u8]) -> (Bytes, Arc<AtomicBool>) {
        let dropped = Arc::new(AtomicBool::new(false));
        let bytes = Bytes::from_owner(TrackedOwner {
            bytes: raw.to_vec(),
            dropped: Arc::clone(&dropped),
        });
        (bytes, dropped)
    }

    fn fixture(name: &str) -> Bytes {
        Bytes::from(
            std::fs::read(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/animated")
                    .join(name),
            )
            .expect("the animated fixture"),
        )
    }

    #[test]
    fn an_animation_s_source_stays_open_until_its_frames_are_forgotten() {
        let _guard = TEST_CACHE_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let bytes = fixture("rgb-twice.gif");
        assert!(!Opened::is_open(&bytes));
        for index in 0..3 {
            decode_frame(&bytes, None, index, (8, 8)).expect("a frame");
        }
        assert!(Opened::is_open(&bytes));
        let copy = Bytes::from(bytes.to_vec());
        assert!(!Opened::is_open(&copy), "keyed by allocation, not content");
        forget_frames(&bytes);
        assert!(!Opened::is_open(&bytes));
    }

    #[test]
    fn decode_and_frames_reuses_one_source_across_frames_and_matches_uncached_pixels() {
        let _guard = TEST_CACHE_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let bytes = fixture("rgb-twice.gif");
        let (frame0, image_frames) =
            decode_and_frames(&bytes, ImageFormat::Gif, None, (64, 64)).expect("decode_and_frames");
        assert!(image_frames.is_some());
        let first = Opened::find(&bytes).expect("cached after decode_and_frames");

        let queried = frames(&bytes).expect("frames hit cached source");
        assert!(queried.is_animated());
        let second = Opened::find(&bytes).expect("still cached after frames");
        assert!(Arc::ptr_eq(&first, &second));

        for index in 0..3 {
            let cached = decode_frame(&bytes, None, index, (64, 64)).expect("cached frame");
            let current = Opened::find(&bytes).expect("still cached after decode_frame");
            assert!(Arc::ptr_eq(&first, &current));

            let uncached_bytes = Bytes::from(bytes.to_vec());
            let uncached =
                decode_frame(&uncached_bytes, None, index, (64, 64)).expect("uncached frame");
            forget_frames(&uncached_bytes);
            assert_eq!(cached.width, uncached.width);
            assert_eq!(cached.height, uncached.height);
            assert_eq!(cached.source_width, uncached.source_width);
            assert_eq!(cached.source_height, uncached.source_height);
            assert_eq!(cached.premultiplied, uncached.premultiplied);
            assert_eq!(cached.rgba, uncached.rgba, "frame {index} pixels match");
            if index == 0 {
                assert_eq!(frame0.rgba, cached.rgba);
            }
        }
        drop(first);
        drop(second);
        forget_frames(&bytes);
        assert!(!Opened::is_open(&bytes));
    }

    #[test]
    fn still_images_skip_opened_cache_and_cfallocator_releases_bytes_on_last_cfrelease() {
        let _guard = TEST_CACHE_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut png_bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png_bytes, 4, 4);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("png header");
            writer
                .write_image_data(&[255; 4 * 4 * 4])
                .expect("png data");
        }
        let still = Bytes::from(png_bytes);
        let decoded = decode(&still, None, (64, 64)).expect("decode still png");
        assert_eq!((decoded.width, decoded.height), (4, 4));
        assert!(!Opened::is_open(&still));

        let (bitmap, image_frames) =
            decode_and_frames(&still, ImageFormat::Png, None, (64, 64)).expect("still png");
        assert_eq!((bitmap.width, bitmap.height), (4, 4));
        assert!(image_frames.is_none());
        assert!(!Opened::is_open(&still));

        let (owned, dropped) = tracked_bytes(&still);
        let cf_data = bytes_cf_data(owned).expect("cf_data");
        assert!(!dropped.load(Ordering::Acquire));
        // SAFETY: `cf_data.0` is a live CFDataRef.
        let retained = unsafe { CFRetain(cf_data.0) };
        drop(cf_data);
        assert!(
            !dropped.load(Ordering::Acquire),
            "CFAllocator must keep Bytes alive while CoreFoundation holds a retain"
        );
        // SAFETY: `retained` holds the remaining CoreFoundation retain on `cf_data`.
        unsafe { CFRelease(retained) };
        assert!(
            dropped.load(Ordering::Acquire),
            "CFAllocator deallocate callback must drop Box<Bytes> when retain count reaches zero"
        );

        for sample in [still, fixture("rgb-twice.gif"), fixture("rgb-thrice.webp")] {
            let (owned, dropped) = tracked_bytes(&sample);
            let source = ImageSource::open_owned(owned).expect("open_owned");
            let _ = decode_from(&source, None, 0, (64, 64)).expect("decode_from");
            // SAFETY: `source.data.0` is a live CFDataRef.
            let extra = unsafe { CFRetain(source.data.0) };
            drop(source);
            assert!(
                !dropped.load(Ordering::Acquire),
                "Bytes must remain live until external CFData retains release"
            );
            // SAFETY: `extra` is the explicit retain acquired above.
            unsafe { CFRelease(extra) };
            assert!(dropped.load(Ordering::Acquire));
        }
    }

    #[test]
    fn opened_cache_evicts_oldest_entries_by_count_and_byte_budget() {
        let _guard = TEST_CACHE_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let raw = fixture("rgb-twice.gif");
        let clones: Vec<Bytes> = (0..=OPEN_ANIMATIONS)
            .map(|_| Bytes::from(raw.to_vec()))
            .collect();
        for bytes in &clones {
            let _ = decode_and_frames(bytes, ImageFormat::Gif, None, (8, 8))
                .expect("decode_and_frames");
        }
        assert!(
            !Opened::is_open(&clones[0]),
            "oldest entry must be evicted once cache exceeds OPEN_ANIMATIONS"
        );
        assert!(Opened::is_open(&clones[OPEN_ANIMATIONS]));
        for bytes in &clones {
            forget_frames(bytes);
        }

        let a = Bytes::from(raw.to_vec());
        let b = Bytes::from(raw.to_vec());
        let source_a = ImageSource::open_owned(a.clone()).expect("open a");
        let source_b = ImageSource::open_owned(b.clone()).expect("open b");
        let budget = a.len();
        Opened::insert_source_with_limits(a.clone(), source_a, OPEN_ANIMATIONS, budget);
        assert!(Opened::is_open(&a));
        Opened::insert_source_with_limits(b.clone(), source_b, OPEN_ANIMATIONS, budget);
        assert!(
            !Opened::is_open(&a),
            "exceeding byte budget must evict oldest entry"
        );
        assert!(Opened::is_open(&b));
        forget_frames(&b);
    }
}
