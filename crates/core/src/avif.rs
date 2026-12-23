//! AVIF still images: the HEIF boxes that name the primary image, its alpha
//! and its rotation, and rav1d, the Rust port of dav1d, for the AV1 data.
//! rav1d builds without its assembly, so no assembler joins the build.

use std::collections::HashMap;
use std::mem::MaybeUninit;
use std::ptr::{self, NonNull};
use std::slice;

use image::{RgbaImage, imageops};
use rav1d::include::dav1d::data::Dav1dData;
use rav1d::include::dav1d::dav1d::{Dav1dContext, Dav1dLogger, Dav1dSettings};
use rav1d::include::dav1d::headers::{
    DAV1D_MC_BT601, DAV1D_MC_BT709, DAV1D_MC_BT2020_CL, DAV1D_MC_BT2020_NCL, DAV1D_MC_FCC, DAV1D_MC_IDENTITY, DAV1D_MC_SMPTE240,
    DAV1D_PIXEL_LAYOUT_I400, DAV1D_PIXEL_LAYOUT_I422, DAV1D_PIXEL_LAYOUT_I444,
};
use rav1d::include::dav1d::picture::Dav1dPicture;
use rav1d::src::lib::{
    dav1d_close, dav1d_data_create, dav1d_data_unref, dav1d_default_settings, dav1d_get_picture, dav1d_open, dav1d_picture_unref, dav1d_send_data,
};

use crate::{Cancel, Error, MAX_PAGE_PIXELS, Result, check_size};

/// Whether `bytes` start an AVIF file: an `ftyp` box naming the `avif` brand.
pub(crate) fn is_avif(bytes: &[u8]) -> bool {
    let Some(size) = bytes.get(..4).map(|size| u32::from_be_bytes([size[0], size[1], size[2], size[3]]) as usize) else { return false };
    if bytes.get(4..8) != Some(b"ftyp") || size < 16 || size > bytes.len() {
        return false;
    }
    // The major brand, then the compatible brands after the minor version.
    let brands = &bytes[8..size];
    brands[..4] == *b"avif" || brands[8..].as_chunks::<4>().0.contains(b"avif")
}

/// The size of the primary image after its rotation.
pub(crate) fn size(bytes: &[u8]) -> Result<(u32, u32)> {
    let container = Container::parse(bytes)?;
    let (width, height) = container.extent(container.primary)?;
    Ok(if container.turns(container.primary) % 2 == 1 { (height, width) } else { (width, height) })
}

/// Decodes the primary image, its alpha item and its transforms to RGBA.
/// The header size passes `check_size` first, and rav1d refuses frames past
/// `MAX_PAGE_PIXELS` before it allocates them, whatever the header says.
// shortcut: grid images (tiles of one picture) and clean-aperture crops are
// refused or ignored; camera files use them, comic converters do not.
pub(crate) fn decode(bytes: &[u8], cancel: &Cancel) -> Result<RgbaImage> {
    let container = Container::parse(bytes)?;
    let primary = container.primary;
    match container.types.get(&primary) {
        Some(b"av01") => {}
        Some(b"grid") => return Err(Error::unsupported("AVIF grid images are not supported")),
        _ => return Err(malformed("the primary item is not an AV1 image")),
    }
    let (width, height) = container.extent(primary)?;
    check_size(width, height)?;
    let mut decoder = Decoder::new()?;
    let color = decoder.decode(&container.data(primary)?)?;
    if (color.width(), color.height()) != (width, height) {
        return Err(malformed("the AV1 frame size differs from the header"));
    }
    let mut image = RgbaImage::new(width, height);
    color.to_rgba(container.matrix(primary), &mut image);
    drop(color);
    if let Some(alpha) = container.alpha(primary) {
        cancel.check()?;
        let plane = decoder.decode(&container.data(alpha)?)?;
        if (plane.width(), plane.height()) != (width, height) {
            return Err(malformed("the alpha plane size differs from the image"));
        }
        plane.to_alpha(&mut image);
        if container.references.iter().any(|reference| reference == &(*b"prem", primary, alpha)) {
            unpremultiply(&mut image);
        }
    }
    cancel.check()?;
    Ok(container.transform(primary, image))
}

fn malformed(what: &str) -> Error {
    Error::Decode(format!("malformed AVIF: {what}"))
}

/// Big-endian fields, read front to back.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.0.len() {
            return Err(malformed("a box ends early"));
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    /// An unsigned number of `n` bytes, at most 8; zero bytes read as 0.
    fn uint(&mut self, n: usize) -> Result<u64> {
        Ok(self.take(n)?.iter().fold(0, |value, &byte| value << 8 | u64::from(byte)))
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.uint(1)? as u8)
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(self.uint(2)? as u16)
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(self.uint(4)? as u32)
    }

    fn kind(&mut self) -> Result<[u8; 4]> {
        Ok(self.take(4)?.try_into().unwrap_or_default())
    }

    /// The version of a full box; its flags come back in the low 24 bits.
    fn version(&mut self) -> Result<(u8, u32)> {
        let word = self.u32()?;
        Ok(((word >> 24) as u8, word & 0xff_ffff))
    }

    /// An item id: 16 bits in version 0 boxes, 32 bits after.
    fn item(&mut self, wide: bool) -> Result<u32> {
        if wide { self.u32() } else { self.u16().map(u32::from) }
    }
}

/// The boxes in `data`, by type, with their contents.
fn boxes(mut data: &[u8]) -> Result<Vec<([u8; 4], &[u8])>> {
    let mut found = Vec::new();
    while !data.is_empty() {
        let mut fields = Fields(data);
        let size = fields.u32()?;
        let kind = fields.kind()?;
        let (header, size) = match size {
            0 => (8, data.len() as u64),
            1 => (16, fields.uint(8)?),
            size => (8, u64::from(size)),
        };
        if size < header || size > data.len() as u64 {
            return Err(malformed("a box overruns its parent"));
        }
        found.push((kind, &data[header as usize..size as usize]));
        data = &data[size as usize..];
    }
    Ok(found)
}

fn child<'a>(boxes: &[([u8; 4], &'a [u8])], kind: &[u8; 4]) -> Option<&'a [u8]> {
    boxes.iter().find(|(found, _)| found == kind).map(|(_, data)| *data)
}

/// Where an item's bytes lie: in the file or in the `idat` box, as extents.
struct Location {
    in_idat: bool,
    extents: Vec<(u64, u64)>,
}

/// The items of an AVIF file's `meta` box.
struct Container<'a> {
    file: &'a [u8],
    idat: &'a [u8],
    primary: u32,
    types: HashMap<u32, [u8; 4]>,
    locations: HashMap<u32, Location>,
    /// (type, from item, to item)
    references: Vec<([u8; 4], u32, u32)>,
    /// The `ipco` boxes, which `ipma` numbers from 1.
    properties: Vec<([u8; 4], &'a [u8])>,
    /// Each item's properties, in the order transforms apply.
    associations: HashMap<u32, Vec<usize>>,
}

impl<'a> Container<'a> {
    fn parse(file: &'a [u8]) -> Result<Self> {
        let top = boxes(file)?;
        let mut meta = Fields(child(&top, b"meta").ok_or_else(|| malformed("no meta box"))?);
        meta.version()?;
        let meta = boxes(meta.0)?;
        let mut container = Container {
            file,
            idat: child(&meta, b"idat").unwrap_or_default(),
            primary: 0,
            types: HashMap::new(),
            locations: HashMap::new(),
            references: Vec::new(),
            properties: Vec::new(),
            associations: HashMap::new(),
        };
        let mut pitm = Fields(child(&meta, b"pitm").ok_or_else(|| malformed("no primary item"))?);
        let (version, _) = pitm.version()?;
        container.primary = pitm.item(version > 0)?;
        if let Some(iinf) = child(&meta, b"iinf") {
            container.item_types(iinf)?;
        }
        if let Some(iloc) = child(&meta, b"iloc") {
            container.item_locations(iloc)?;
        }
        if let Some(iref) = child(&meta, b"iref") {
            container.item_references(iref)?;
        }
        if let Some(iprp) = child(&meta, b"iprp") {
            let iprp = boxes(iprp)?;
            container.properties = boxes(child(&iprp, b"ipco").unwrap_or_default())?;
            if let Some(ipma) = child(&iprp, b"ipma") {
                container.item_properties(ipma)?;
            }
        }
        Ok(container)
    }

    fn item_types(&mut self, iinf: &[u8]) -> Result<()> {
        let mut fields = Fields(iinf);
        let (version, _) = fields.version()?;
        fields.take(if version == 0 { 2 } else { 4 })?;
        for (kind, infe) in boxes(fields.0)? {
            let mut infe = Fields(infe);
            let (version, _) = infe.version()?;
            if kind != *b"infe" || version < 2 {
                continue;
            }
            let item = infe.item(version > 2)?;
            infe.u16()?; // protection index
            self.types.insert(item, infe.kind()?);
        }
        Ok(())
    }

    fn item_locations(&mut self, iloc: &[u8]) -> Result<()> {
        let mut fields = Fields(iloc);
        let (version, _) = fields.version()?;
        let sizes = fields.u8()?;
        let (offset_size, length_size) = (usize::from(sizes >> 4), usize::from(sizes & 15));
        let sizes = fields.u8()?;
        let base_size = usize::from(sizes >> 4);
        let index_size = if version > 0 { usize::from(sizes & 15) } else { 0 };
        if [offset_size, length_size, base_size, index_size].iter().any(|&size| size > 8) {
            return Err(malformed("an iloc field is wider than 8 bytes"));
        }
        let count = if version < 2 { u32::from(fields.u16()?) } else { fields.u32()? };
        // Extents of zero-width fields take no bytes, so the box size bounds them.
        let mut budget = iloc.len();
        for _ in 0..count {
            let item = fields.item(version == 2)?;
            let method = if version > 0 { fields.u16()? & 15 } else { 0 };
            fields.u16()?; // data reference index
            let base = fields.uint(base_size)?;
            let extents = fields.u16()?;
            let mut location = Location { in_idat: method == 1, extents: Vec::new() };
            for _ in 0..extents {
                budget = budget.checked_sub(1).ok_or_else(|| malformed("iloc lists more extents than it has bytes"))?;
                fields.uint(index_size)?;
                let offset = base.checked_add(fields.uint(offset_size)?).ok_or_else(|| malformed("an extent overflows"))?;
                location.extents.push((offset, fields.uint(length_size)?));
            }
            if method <= 1 {
                self.locations.insert(item, location);
            }
        }
        Ok(())
    }

    fn item_references(&mut self, iref: &[u8]) -> Result<()> {
        let mut fields = Fields(iref);
        let (version, _) = fields.version()?;
        for (kind, reference) in boxes(fields.0)? {
            let mut reference = Fields(reference);
            let from = reference.item(version > 0)?;
            for _ in 0..reference.u16()? {
                self.references.push((kind, from, reference.item(version > 0)?));
            }
        }
        Ok(())
    }

    fn item_properties(&mut self, ipma: &[u8]) -> Result<()> {
        let mut fields = Fields(ipma);
        let (version, flags) = fields.version()?;
        for _ in 0..fields.u32()? {
            let item = fields.item(version > 0)?;
            let associations = self.associations.entry(item).or_default();
            for _ in 0..fields.u8()? {
                // The top bit marks an essential property.
                let index = if flags & 1 == 1 { usize::from(fields.u16()? & 0x7fff) } else { usize::from(fields.u8()? & 0x7f) };
                if index > 0 {
                    associations.push(index - 1);
                }
            }
        }
        Ok(())
    }

    /// The properties of `item`, in their association order.
    fn properties(&self, item: u32) -> impl Iterator<Item = ([u8; 4], &'a [u8])> + '_ {
        let indices = self.associations.get(&item).map_or(&[][..], Vec::as_slice);
        indices.iter().filter_map(|&index| self.properties.get(index).copied())
    }

    fn property(&self, item: u32, kind: &[u8; 4]) -> Option<&'a [u8]> {
        self.properties(item).find(|(found, _)| found == kind).map(|(_, data)| data)
    }

    /// The `ispe` size of `item`, before transforms.
    fn extent(&self, item: u32) -> Result<(u32, u32)> {
        let mut ispe = Fields(self.property(item, b"ispe").ok_or_else(|| malformed("the image has no size"))?);
        ispe.version()?;
        Ok((ispe.u32()?, ispe.u32()?))
    }

    /// The quarter turns of `item`'s `irot` property.
    fn turns(&self, item: u32) -> u8 {
        self.property(item, b"irot").and_then(|irot| irot.first()).map_or(0, |angle| angle & 3)
    }

    /// The matrix and range of an `nclx` color property, when `item` has one.
    fn matrix(&self, item: u32) -> Option<(u32, bool)> {
        let colr = self.properties(item).filter(|(kind, _)| kind == b"colr").find(|(_, data)| data.starts_with(b"nclx"))?.1;
        let mut fields = Fields(colr.get(8..)?);
        Some((u32::from(fields.u16().ok()?), fields.u8().ok()? & 0x80 != 0))
    }

    /// The alpha plane of `item`: an AV1 item that refers to it as auxiliary
    /// and says it holds alpha.
    fn alpha(&self, item: u32) -> Option<u32> {
        self.references.iter().filter(|(kind, _, to)| kind == b"auxl" && *to == item).map(|&(_, from, _)| from).find(|&from| {
            self.types.get(&from) == Some(b"av01")
                && self.property(from, b"auxC").and_then(|auxc| auxc.get(4..)).is_some_and(|urn| {
                    urn.starts_with(b"urn:mpeg:mpegB:cicp:systems:auxiliary:alpha") || urn.starts_with(b"urn:mpeg:hevc:2015:auxid:1")
                })
        })
    }

    /// The bytes of `item`, at most as many as the file holds.
    fn data(&self, item: u32) -> Result<Vec<u8>> {
        let location = self.locations.get(&item).ok_or_else(|| malformed("an item has no location"))?;
        let source = if location.in_idat { self.idat } else { self.file };
        let mut data = Vec::new();
        for &(offset, length) in &location.extents {
            let start = usize::try_from(offset).ok().filter(|&start| start <= source.len());
            let start = start.ok_or_else(|| malformed("an item lies outside the file"))?;
            // A length of 0 runs to the end of the source.
            let end = if length == 0 { Some(source.len()) } else { usize::try_from(length).ok().and_then(|length| start.checked_add(length)) };
            let end = end.filter(|&end| end <= source.len()).ok_or_else(|| malformed("an item lies outside the file"))?;
            if data.len() + end - start > self.file.len() {
                return Err(malformed("an item is larger than the file"));
            }
            data.extend_from_slice(&source[start..end]);
        }
        Ok(data)
    }

    /// Applies `item`'s rotations and mirrors in their association order.
    fn transform(&self, item: u32, mut image: RgbaImage) -> RgbaImage {
        for (kind, data) in self.properties(item) {
            let Some(&value) = data.first() else { continue };
            image = match (&kind, value) {
                // irot turns anticlockwise.
                (b"irot", angle) if angle & 3 == 1 => imageops::rotate270(&image),
                (b"irot", angle) if angle & 3 == 2 => imageops::rotate180(&image),
                (b"irot", angle) if angle & 3 == 3 => imageops::rotate90(&image),
                // imir axis 0 swaps top and bottom, axis 1 left and right.
                (b"imir", axis) if axis & 1 == 0 => imageops::flip_vertical(&image),
                (b"imir", _) => imageops::flip_horizontal(&image),
                _ => continue,
            };
        }
        image
    }
}

fn unpremultiply(image: &mut RgbaImage) {
    for pixel in image.pixels_mut() {
        let alpha = u32::from(pixel[3]);
        if alpha > 0 && alpha < 255 {
            for channel in &mut pixel.0[..3] {
                *channel = (u32::from(*channel) * 255 / alpha).min(255) as u8;
            }
        }
    }
}

/// A rav1d decoder for one picture at a time.
struct Decoder(Option<Dav1dContext>);

impl Decoder {
    fn new() -> Result<Self> {
        let mut settings = MaybeUninit::<Dav1dSettings>::uninit();
        // SAFETY: the pointer is valid for writes, and the call writes every field.
        unsafe { dav1d_default_settings(NonNull::from(&mut settings).cast()) };
        // SAFETY: dav1d_default_settings initialized the settings.
        let settings = unsafe { settings.assume_init_mut() };
        settings.n_threads = 0; // one thread per core
        settings.max_frame_delay = 1;
        settings.all_layers = 0; // the full picture of a layered image, without the layers before it
        settings.frame_size_limit = MAX_PAGE_PIXELS as u32;
        // SAFETY: a logger without a callback logs nothing, so it never calls through the null cookie.
        settings.logger = unsafe { Dav1dLogger::new(None, None) };
        let mut context = None;
        // SAFETY: both pointers are valid, and the settings are initialized.
        let result = unsafe { dav1d_open(Some(NonNull::from(&mut context)), Some(NonNull::from(settings))) };
        check(result.0)?;
        Ok(Decoder(context))
    }

    /// Decodes one AV1 temporal unit to its picture.
    fn decode(&mut self, av1: &[u8]) -> Result<Picture> {
        let context = self.0.ok_or_else(|| malformed("the AV1 decoder did not open"))?;
        let mut data = Dav1dData::default();
        // SAFETY: `data` is valid for writes; the buffer it returns holds `av1.len()` bytes.
        let buffer = unsafe { dav1d_data_create(Some(NonNull::from(&mut data)), av1.len()) };
        if buffer.is_null() {
            return Err(Error::Limit(format!("cannot allocate {} bytes for AVIF data", av1.len())));
        }
        // SAFETY: the buffer holds `av1.len()` bytes and does not overlap `av1`.
        unsafe { ptr::copy_nonoverlapping(av1.as_ptr(), buffer, av1.len()) };
        let mut picture = Picture(Dav1dPicture::default());
        let result = loop {
            if data.sz > 0 {
                // SAFETY: the context is open and `data` came from dav1d_data_create.
                let sent = unsafe { dav1d_send_data(Some(context), Some(NonNull::from(&mut data))) }.0;
                if sent != 0 && sent != -libc::EAGAIN {
                    break sent;
                }
            }
            // SAFETY: the context is open and the picture is valid for writes.
            let got = unsafe { dav1d_get_picture(Some(context), Some(NonNull::from(&mut picture.0))) }.0;
            if got != -libc::EAGAIN || data.sz == 0 {
                break got;
            }
        };
        // SAFETY: `data` came from dav1d_data_create; unref releases what the decoder did not take.
        unsafe { dav1d_data_unref(Some(NonNull::from(&mut data))) };
        check(result)?;
        let p = &picture.0;
        let chroma = p.p.layout == DAV1D_PIXEL_LAYOUT_I400 || (p.data[1].is_some() && p.data[2].is_some() && p.stride[1] > 0);
        if p.data[0].is_none() || p.stride[0] <= 0 || !chroma {
            return Err(malformed("the AV1 decoder returned no picture"));
        }
        Ok(picture)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: the context came from dav1d_open; close accepts a closed one too.
        unsafe { dav1d_close(Some(NonNull::from(&mut self.0))) };
    }
}

/// rav1d returns 0 or a negated errno.
fn check(result: i32) -> Result<()> {
    match -result {
        0 => Ok(()),
        libc::ERANGE => Err(Error::Limit(format!("AVIF frame exceeds {MAX_PAGE_PIXELS} decoded pixels"))),
        libc::ENOMEM => Err(Error::Limit("AVIF frame does not fit in memory".into())),
        errno => Err(Error::Decode(format!("AV1 data does not decode (error {errno})"))),
    }
}

/// A decoded picture, released on drop.
struct Picture(Dav1dPicture);

impl Drop for Picture {
    fn drop(&mut self) {
        // SAFETY: the picture came from dav1d_get_picture or is empty, which unref accepts.
        unsafe { dav1d_picture_unref(Some(NonNull::from(&mut self.0))) };
    }
}

/// A sample type of a picture plane.
trait Sample {
    const BYTES: usize;
    fn get(row: &[u8], x: usize) -> i32;
}

struct Narrow;
struct Wide;

impl Sample for Narrow {
    const BYTES: usize = 1;
    fn get(row: &[u8], x: usize) -> i32 {
        i32::from(row[x])
    }
}

impl Sample for Wide {
    const BYTES: usize = 2;
    fn get(row: &[u8], x: usize) -> i32 {
        i32::from(u16::from_ne_bytes([row[2 * x], row[2 * x + 1]]))
    }
}

/// Fixed-point YUV to RGB factors, scaled by 2^16, that map samples
/// straight to 8 bits.
struct Factors {
    luma_offset: i32,
    luma: i32,
    chroma_offset: i32,
    r_cr: i32,
    g_cb: i32,
    g_cr: i32,
    b_cb: i32,
    identity: bool,
}

impl Factors {
    fn new(matrix: u32, full_range: bool, bits: i32) -> Self {
        let max = f64::from((1 << bits) - 1);
        let step = f64::from(1 << (bits - 8));
        let (luma_offset, luma_range, chroma_range) = if full_range { (0.0, max, max) } else { (16.0 * step, 219.0 * step, 224.0 * step) };
        let (kr, kb) = match matrix {
            DAV1D_MC_BT709 => (0.2126, 0.0722),
            DAV1D_MC_FCC => (0.30, 0.11),
            DAV1D_MC_SMPTE240 => (0.212, 0.087),
            DAV1D_MC_BT2020_NCL | DAV1D_MC_BT2020_CL => (0.2627, 0.0593),
            // BT.601 also stands in for an unspecified matrix, as in libavif.
            _ => (0.299, 0.114),
        };
        let kg = 1.0 - kr - kb;
        let scale = |factor: f64, range: f64| (factor * 255.0 / range * 65536.0).round() as i32;
        Factors {
            luma_offset: luma_offset as i32,
            luma: scale(1.0, luma_range),
            chroma_offset: 1 << (bits - 1),
            r_cr: scale(2.0 * (1.0 - kr), chroma_range),
            g_cb: scale(2.0 * kb * (1.0 - kb) / kg, chroma_range),
            g_cr: scale(2.0 * kr * (1.0 - kr) / kg, chroma_range),
            b_cb: scale(2.0 * (1.0 - kb), chroma_range),
            identity: matrix == DAV1D_MC_IDENTITY,
        }
    }
}

fn to_u8(value: i32) -> u8 {
    ((value + (1 << 15)) >> 16).clamp(0, 255) as u8
}

impl Picture {
    fn width(&self) -> u32 {
        self.0.p.w as u32
    }

    fn height(&self) -> u32 {
        self.0.p.h as u32
    }

    /// The rows of plane `index`, and the right shifts from luma to its
    /// samples.
    fn plane(&self, index: usize) -> (&[u8], usize, (u32, u32)) {
        let shifts = match (index, self.0.p.layout) {
            (0, _) | (_, DAV1D_PIXEL_LAYOUT_I444) => (0, 0),
            (_, DAV1D_PIXEL_LAYOUT_I422) => (1, 0),
            _ => (1, 1),
        };
        let stride = self.0.stride[usize::from(index > 0)] as usize;
        let rows = (self.height() as usize + shifts.1 as usize) >> shifts.1;
        let Some(data) = self.0.data[index] else { return (&[], stride, shifts) };
        // SAFETY: rav1d allocates every plane as `rows` rows of `stride` bytes,
        // which live until the picture is unreferenced on drop.
        let plane = unsafe { slice::from_raw_parts(data.as_ptr().cast::<u8>(), stride * rows) };
        (plane, stride, shifts)
    }

    /// Writes the picture's colors into the RGB of `image`; `nclx` overrides
    /// the matrix and range of the AV1 sequence header.
    fn to_rgba(&self, nclx: Option<(u32, bool)>, image: &mut RgbaImage) {
        // SAFETY: a decoded picture carries its sequence header until it is unreferenced.
        let header = self.0.seq_hdr.map(|header| unsafe { header.as_ref() });
        let (matrix, full_range) = nclx.unwrap_or_else(|| header.map_or((DAV1D_MC_BT601, false), |header| (header.mtrx, header.color_range != 0)));
        let factors = Factors::new(matrix, full_range, self.0.p.bpc);
        if self.0.p.bpc > 8 { self.convert::<Wide>(&factors, image) } else { self.convert::<Narrow>(&factors, image) }
    }

    fn convert<S: Sample>(&self, f: &Factors, image: &mut RgbaImage) {
        let width = self.width() as usize;
        let (y_plane, y_stride, _) = self.plane(0);
        let mono = self.0.p.layout == DAV1D_PIXEL_LAYOUT_I400;
        let (u_plane, c_stride, (sx, sy)) = self.plane(1);
        let (v_plane, _, _) = self.plane(2);
        for (y, out) in image.chunks_exact_mut(4 * width).enumerate() {
            let luma = &y_plane[y * y_stride..][..width * S::BYTES];
            if mono {
                for (x, pixel) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let gray = to_u8((S::get(luma, x) - f.luma_offset) * f.luma);
                    *pixel = [gray, gray, gray, 255];
                }
                continue;
            }
            let row = (y >> sy) * c_stride;
            let chroma_width = (width + (1 << sx) - 1) >> sx;
            let (u, v) = (&u_plane[row..][..chroma_width * S::BYTES], &v_plane[row..][..chroma_width * S::BYTES]);
            for (x, pixel) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let (luma, cb, cr) = (S::get(luma, x), S::get(u, x >> sx), S::get(v, x >> sx));
                if f.identity {
                    // GBR in the planes: G in Y, B in U, R in V.
                    let channel = |value: i32| to_u8((value - f.luma_offset) * f.luma);
                    *pixel = [channel(cr), channel(luma), channel(cb), 255];
                    continue;
                }
                let luma = (luma - f.luma_offset) * f.luma;
                let (cb, cr) = (cb - f.chroma_offset, cr - f.chroma_offset);
                *pixel = [to_u8(luma + f.r_cr * cr), to_u8(luma - f.g_cb * cb - f.g_cr * cr), to_u8(luma + f.b_cb * cb), 255];
            }
        }
    }

    /// Writes the luma of an alpha picture into the alpha of `image`.
    fn to_alpha(&self, image: &mut RgbaImage) {
        // SAFETY: a decoded picture carries its sequence header until it is unreferenced.
        let full_range = self.0.seq_hdr.is_none_or(|header| unsafe { header.as_ref() }.color_range != 0);
        let factors = Factors::new(DAV1D_MC_IDENTITY, full_range, self.0.p.bpc);
        let wide = self.0.p.bpc > 8;
        let width = self.width() as usize;
        let (plane, stride, _) = self.plane(0);
        for (y, out) in image.chunks_exact_mut(4 * width).enumerate() {
            let row = &plane[y * stride..];
            for (x, pixel) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let sample = if wide { Wide::get(row, x) } else { Narrow::get(row, x) };
                pixel[3] = to_u8((sample - factors.luma_offset) * factors.luma);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        [&(8 + body.len() as u32).to_be_bytes()[..], kind, body].concat()
    }

    #[test]
    fn extents_without_bytes_stop_at_the_box_size() {
        // Version 0 with zero-width offsets and lengths: item 1 with 65535
        // extents that take no bytes.
        let iloc = boxed(b"iloc", &[0, 0, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0xff, 0xff]);
        let pitm = boxed(b"pitm", &[0, 0, 0, 0, 0, 1]);
        let meta = boxed(b"meta", &[&[0, 0, 0, 0][..], &pitm, &iloc].concat());
        let file = [boxed(b"ftyp", b"avif\0\0\0\0avif"), meta].concat();
        assert!(is_avif(&file));
        let error = Container::parse(&file).err().unwrap();
        assert!(error.to_string().contains("more extents"), "{error}");
    }
}
