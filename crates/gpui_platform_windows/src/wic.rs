use anyhow::{Context as _, Result, ensure};
use gpui::ImageDecodeLimits;
use std::ptr;
use windows::{
    Win32::{
        Graphics::Imaging::{
            CLSID_WICImagingFactory, GUID_ContainerFormatGif, GUID_ContainerFormatJpeg,
            GUID_ContainerFormatPng, GUID_ContainerFormatTiff, GUID_WICPixelFormat32bppBGRA,
            IWICBitmapFrameDecode, IWICImagingFactory, IWICMetadataQueryReader,
            IWICPixelFormatInfo, WICBitmapCacheOnLoad, WICBitmapEncoderNoCache,
            WICBitmapTransformFlipHorizontal, WICBitmapTransformFlipVertical,
            WICBitmapTransformOptions, WICBitmapTransformRotate90, WICBitmapTransformRotate180,
            WICBitmapTransformRotate270, WICConvertBitmapSource, WICDecodeMetadataCacheOnDemand,
        },
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, StructuredStorage::PROPVARIANT},
        UI::Shell::{IStream_Read, IStream_Reset, IStream_Size, SHCreateMemStream},
    },
    core::{GUID, Interface as _, PCWSTR, w},
};

/// Encodes the first frame with the WIC codecs installed on this machine, turned
/// the way its metadata says to show it.
pub(crate) fn convert_to_png(bytes: &[u8], limits: ImageDecodeLimits) -> Result<Vec<u8>> {
    let ImageDecodeLimits {
        max_image_bytes,
        max_frame_bytes,
    } = limits;
    ensure!(
        !bytes.is_empty()
            && bytes.len() as u64 <= max_image_bytes
            && u32::try_from(bytes.len()).is_ok(),
        "invalid clipboard image length"
    );

    // SAFETY: WindowsPlatform initializes OLE on the calling thread. All COM objects
    // stay in this apartment. SHCreateMemStream copies the bounded input, and the
    // streams outlive their codecs. Null vendor pointers allow WIC codec selection.
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let input = SHCreateMemStream(Some(bytes)).context("creating WIC input stream")?;
        let decoder =
            factory.CreateDecoderFromStream(&input, ptr::null(), WICDecodeMetadataCacheOnDemand)?;
        let frame = decoder.GetFrame(0)?;
        let (mut width, mut height) = (0, 0);
        frame.GetSize(&mut width, &mut height)?;
        let container = decoder.GetContainerFormat()?;
        let gif = container == GUID_ContainerFormatGif;
        let limit = if gif || decoder.GetFrameCount()? > 1 {
            max_frame_bytes
        } else {
            max_image_bytes
        };
        let info: IWICPixelFormatInfo = factory
            .CreateComponentInfo(&frame.GetPixelFormat()?)?
            .cast()?;
        let pixel_bytes = info.GetBitsPerPixel()?.div_ceil(8).max(4);
        ensure!(
            width > 0
                && height > 0
                && u64::from(width) * u64::from(height) <= limit / u64::from(pixel_bytes),
            "clipboard image exceeds the decode limit"
        );

        let (mut canvas_width, mut canvas_height, left, top) = if gif {
            let screen = decoder.GetMetadataQueryReader()?;
            let descriptor = frame.GetMetadataQueryReader()?;
            (
                gif_field(&screen, w!("/logscrdesc/Width"))?,
                gif_field(&screen, w!("/logscrdesc/Height"))?,
                gif_field(&descriptor, w!("/imgdesc/Left"))?,
                gif_field(&descriptor, w!("/imgdesc/Top"))?,
            )
        } else {
            (width, height, 0, 0)
        };
        ensure!(
            left <= canvas_width
                && width <= canvas_width - left
                && top <= canvas_height
                && height <= canvas_height - top,
            "invalid GIF frame bounds"
        );
        let area = u64::from(canvas_width) * u64::from(canvas_height);
        ensure!(
            area <= limit / 4,
            "clipboard canvas exceeds the decode limit"
        );

        let mut source = WICConvertBitmapSource(&GUID_WICPixelFormat32bppBGRA, &frame)?;
        // The PNG has no orientation of its own, so its pixels have to be turned.
        if let Some(transform) = orientation_transform(&container, &frame) {
            // A rotator reads its source out of order, which is slow without a bitmap.
            let bitmap = factory.CreateBitmapFromSource(&source, WICBitmapCacheOnLoad)?;
            let rotator = factory.CreateBitmapFlipRotator()?;
            rotator.Initialize(&bitmap, transform)?;
            rotator.GetSize(&mut width, &mut height)?;
            (canvas_width, canvas_height) = (width, height);
            source = rotator.cast()?;
        }
        let output = SHCreateMemStream(None).context("creating PNG output stream")?;
        let encoder = factory.CreateEncoder(&GUID_ContainerFormatPng, ptr::null())?;
        encoder.Initialize(&output, WICBitmapEncoderNoCache)?;
        let mut destination = None;
        encoder.CreateNewFrame(&mut destination, ptr::null_mut())?;
        let destination = destination.context("missing WIC encoder frame")?;
        destination.Initialize(None)?;
        destination.SetSize(canvas_width, canvas_height)?;
        let mut format = GUID_WICPixelFormat32bppBGRA;
        destination.SetPixelFormat(&mut format)?;
        ensure!(
            format == GUID_WICPixelFormat32bppBGRA,
            "PNG encoder rejected BGRA"
        );

        if (width, height) == (canvas_width, canvas_height) {
            destination.WriteSource(&source, ptr::null())?;
        } else {
            // SAFETY: The validated frame fits in the transparent canvas from
            // (left, top) through its final row. Both calls finish before drop.
            let mut canvas = vec![0; u32::try_from(area * 4)? as usize];
            let stride = canvas_width * 4;
            let offset = top * stride + left * 4;
            source.CopyPixels(ptr::null(), stride, &mut canvas[offset as usize..])?;
            destination.WritePixels(canvas_height, stride, &canvas)?;
        }
        destination.Commit()?;
        encoder.Commit()?;

        let len = IStream_Size(&output)?;
        ensure!(
            len > 0 && len <= max_image_bytes,
            "invalid clipboard PNG length"
        );
        let len = u32::try_from(len)?;
        IStream_Reset(&output)?;
        let mut png = vec![0; len as usize];
        // SAFETY: IStream_Read writes exactly `len` bytes or fails, and does
        // not retain the pointer to the writable vector.
        IStream_Read(&output, png.as_mut_ptr().cast(), len)?;
        Ok(png)
    }
}

/// The transform that shows the frame of a JPEG or TIFF upright, if it needs one.
fn orientation_transform(
    container: &GUID,
    frame: &IWICBitmapFrameDecode,
) -> Option<WICBitmapTransformOptions> {
    let query = if *container == GUID_ContainerFormatJpeg {
        w!("/app1/ifd/{ushort=274}")
    } else if *container == GUID_ContainerFormatTiff {
        w!("/ifd/{ushort=274}")
    } else {
        return None;
    };
    let mut value = PROPVARIANT::default();
    // SAFETY: The query is static and null-terminated. The initialized output
    // is cleared by PROPVARIANT's destructor. A missing orientation is an error.
    unsafe {
        let reader = frame.GetMetadataQueryReader().ok()?;
        reader.GetMetadataByName(query, &mut value).ok()?;
    }
    // WIC flips an image before it turns it clockwise.
    let flip_and_turn = |turn: WICBitmapTransformOptions| {
        WICBitmapTransformOptions(turn.0 | WICBitmapTransformFlipHorizontal.0)
    };
    Some(match u32::try_from(&value).ok()? {
        2 => WICBitmapTransformFlipHorizontal,
        3 => WICBitmapTransformRotate180,
        4 => WICBitmapTransformFlipVertical,
        5 => flip_and_turn(WICBitmapTransformRotate270),
        6 => WICBitmapTransformRotate90,
        7 => flip_and_turn(WICBitmapTransformRotate90),
        8 => WICBitmapTransformRotate270,
        _ => return None,
    })
}

/// # Safety
/// `name` must point to a null-terminated UTF-16 metadata query for the call.
unsafe fn gif_field(reader: &IWICMetadataQueryReader, name: PCWSTR) -> Result<u32> {
    let mut value = PROPVARIANT::default();
    // SAFETY: The caller supplies a static, null-terminated WIC query. The
    // initialized output is cleared by PROPVARIANT's destructor.
    unsafe { reader.GetMetadataByName(name, &mut value)? };
    Ok(u32::try_from(&value)?)
}
