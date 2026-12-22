use std::mem::ManuallyDrop;

use thiserror::Error;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT, DXGI_FORMAT_AYUV, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL,
    DXGI_SAMPLE_DESC,
};
use windows::core::Interface;

use crate::VideoPixelFormat;

pub(crate) const SURFACE_COUNT: usize = 3;

#[derive(Debug, Error)]
pub enum Error {
    #[error("D3D11 video processor creation failed: {0}")]
    Processor(#[source] windows::core::Error),
    #[error("GPU does not support the selected RGB input and {0} output video processing")]
    UnsupportedFormatConversion(VideoPixelFormat),
    #[error("D3D11 YUV texture allocation returned no texture")]
    MissingTexture,
    #[error("D3D11 video processor view creation returned no view")]
    MissingView,
    #[error("captured frames have unsupported DXGI format {0}")]
    UnsupportedCaptureFormat(i32),
}

pub struct BgraToYuvConverter {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    surfaces: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    next_surface: usize,
}

impl BgraToYuvConverter {
    /// Converts frames of `input` size into pictures of `output` size,
    /// scaling them down when it is smaller.
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        input: (u32, u32),
        output: (u32, u32),
        frames_per_second: u32,
        pixel_format: VideoPixelFormat,
    ) -> Result<Self, Error> {
        // Safety: all COM interfaces originate from one D3D11 device and remain
        // owned by this converter on the capture worker thread.
        unsafe {
            let video_device: ID3D11VideoDevice = device.cast().map_err(Error::Processor)?;
            let video_context: ID3D11VideoContext = context.cast().map_err(Error::Processor)?;
            let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: frames_per_second,
                    Denominator: 1,
                },
                InputWidth: input.0,
                InputHeight: input.1,
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: frames_per_second,
                    Denominator: 1,
                },
                OutputWidth: output.0,
                OutputHeight: output.1,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let enumerator = video_device
                .CreateVideoProcessorEnumerator(&content)
                .map_err(Error::Processor)?;
            let bgra_support = enumerator
                .CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM)
                .map_err(Error::Processor)?;
            let output_format = match pixel_format {
                VideoPixelFormat::Yuv420 => DXGI_FORMAT_NV12,
                VideoPixelFormat::Yuv444 => DXGI_FORMAT_AYUV,
            };
            let output_support = enumerator
                .CheckVideoProcessorFormat(output_format)
                .map_err(Error::Processor)?;
            if bgra_support & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32 == 0
                || output_support & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32 == 0
            {
                return Err(Error::UnsupportedFormatConversion(pixel_format));
            }
            let processor = video_device
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(Error::Processor)?;
            configure_processor(&video_context, &processor, input, output);
            let surfaces = create_surfaces(
                device,
                &video_device,
                &enumerator,
                output.0,
                output.1,
                output_format,
            )?;
            Ok(Self {
                video_device,
                video_context,
                enumerator,
                processor,
                surfaces,
                next_surface: 0,
            })
        }
    }

    pub fn convert(&mut self, bgra: &ID3D11Texture2D) -> Result<&ID3D11Texture2D, Error> {
        // Safety: the input texture belongs to the same device and the returned
        // YUV texture stays alive in the converter's fixed three-surface pool.
        unsafe {
            let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };
            let mut input_view = None;
            self.video_device
                .CreateVideoProcessorInputView(
                    bgra,
                    &self.enumerator,
                    &input_desc,
                    Some(&mut input_view),
                )
                .map_err(Error::Processor)?;
            let input_view = input_view.ok_or(Error::MissingView)?;
            let output_index = self.next_surface;
            self.next_surface = (self.next_surface + 1) % self.surfaces.len();
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(input_view.clone())),
                ..Default::default()
            };
            let result = self.video_context.VideoProcessorBlt(
                &self.processor,
                &self.surfaces[output_index].1,
                0,
                std::slice::from_ref(&stream),
            );
            // Release the interface copy stored in the C-compatible ManuallyDrop field.
            let _ = ManuallyDrop::take(&mut stream.pInputSurface);
            result.map_err(Error::Processor)?;
            Ok(&self.surfaces[output_index].0)
        }
    }
}

/// Sets full-frame rectangles, which scale the whole `input` frame to the
/// whole `output` picture, and the color spaces for one input stream.
fn configure_processor(
    video_context: &ID3D11VideoContext,
    processor: &ID3D11VideoProcessor,
    input: (u32, u32),
    output: (u32, u32),
) {
    let rect = |(width, height): (u32, u32)| RECT {
        left: 0,
        top: 0,
        right: width as i32,
        bottom: height as i32,
    };
    let (source, target) = (rect(input), rect(output));
    // Safety: the processor was created on the device that owns `video_context`.
    unsafe {
        video_context.VideoProcessorSetOutputTargetRect(processor, true, Some(&target));
        video_context.VideoProcessorSetStreamFrameFormat(
            processor,
            0,
            D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        );
        video_context.VideoProcessorSetStreamSourceRect(processor, 0, true, Some(&source));
        video_context.VideoProcessorSetStreamDestRect(processor, 0, true, Some(&target));
        // Desktop capture is full-range RGB. Make the RGB -> studio-range
        // BT.709 conversion explicit so drivers do not choose SD-video
        // defaults and the bitstream's color metadata matches its pixels.
        if let Ok(video_context1) = video_context.cast::<ID3D11VideoContext1>() {
            video_context1.VideoProcessorSetStreamColorSpace1(
                processor,
                0,
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
            );
            video_context1.VideoProcessorSetOutputColorSpace1(
                processor,
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            );
        }
    }
}

/// Allocates the output texture pool and a processor view for each texture.
fn create_surfaces(
    device: &ID3D11Device,
    video_device: &ID3D11VideoDevice,
    enumerator: &ID3D11VideoProcessorEnumerator,
    width: u32,
    height: u32,
    output_format: DXGI_FORMAT,
) -> Result<Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>, Error> {
    let texture_desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: output_format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let output_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
        ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
        },
    };
    let mut surfaces = Vec::with_capacity(SURFACE_COUNT);
    for _ in 0..SURFACE_COUNT {
        // Safety: the enumerator and video device belong to `device`.
        unsafe {
            let mut texture = None;
            device
                .CreateTexture2D(&texture_desc, None, Some(&mut texture))
                .map_err(Error::Processor)?;
            let texture = texture.ok_or(Error::MissingTexture)?;
            let mut view = None;
            video_device
                .CreateVideoProcessorOutputView(&texture, enumerator, &output_desc, Some(&mut view))
                .map_err(Error::Processor)?;
            surfaces.push((texture, view.ok_or(Error::MissingView)?));
        }
    }
    Ok(surfaces)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a D3D11 video processor"]
    fn a_smaller_output_scales_the_whole_frame_down() {
        let (device, context) = windows_capture::d3d11::create_d3d_device().unwrap();
        // White on the left half, black on the right.
        let pixels: Vec<u32> = (0..256 * 256)
            .map(|i| {
                if i % 256 < 128 {
                    0xffffffff
                } else {
                    0xff000000
                }
            })
            .collect();
        let desc = D3D11_TEXTURE2D_DESC {
            Width: 256,
            Height: 256,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            ..Default::default()
        };
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: 256 * 4,
            ..Default::default()
        };
        let mut texture = None;
        unsafe { device.CreateTexture2D(&desc, Some(&data), Some(&mut texture)) }.unwrap();
        let mut converter = BgraToYuvConverter::new(
            &device,
            &context,
            (256, 256),
            (192, 192),
            30,
            VideoPixelFormat::Yuv420,
        )
        .unwrap();
        let output = converter.convert(&texture.unwrap()).unwrap().clone();
        let mut output_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { output.GetDesc(&mut output_desc) };
        assert_eq!((output_desc.Width, output_desc.Height), (192, 192));

        // Read the luma back: the edge between white and black is now in
        // the middle of 192 columns, not 256.
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..output_desc
        };
        let mut staging = None;
        unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }.unwrap();
        let staging = staging.unwrap();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        let row = unsafe {
            context.CopyResource(&staging, &output);
            context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .unwrap();
            let row = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), 192).to_vec();
            context.Unmap(&staging, 0);
            row
        };
        // Studio range: white is 235 and black 16.
        assert!(row[..90].iter().all(|&y| y > 225), "{row:?}");
        assert!(row[102..].iter().all(|&y| y < 26), "{row:?}");
    }
}
