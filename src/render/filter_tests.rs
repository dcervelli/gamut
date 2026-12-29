//! What the resampling filters actually produce, checked against arithmetic
//! done on the CPU.
//!
//! These run a real pipeline on a real adapter, which is the only way to cover
//! the parts that have no CPU equivalent: the bind group layouts, the coarse
//! chain's render passes, and the shader itself. Where no adapter can be had —
//! a machine with no GPU, or a CI container without one — they report success
//! rather than failing for a reason that has nothing to do with the code.

use half::f16;

use super::composite::{Backdrop, Composite};
use super::gpu;
use super::image_layer::{Draw, ImageLayer};
use super::output::{Encoding, Output};
use super::shader_codes;
use super::{Color, Placement, Scene, UI_FORMAT, UiPaint, Upscale, WORKING_FORMAT};
use crate::image::color::{Primaries, Transfer};
use crate::image::display::{Colormap, Display, Headroom, Startup, ToneMap};
use crate::image::orient::{self, Turn};
use crate::image::stats::Stats;
use crate::image::{AlphaMode, Channels, ColorSpace, DecodedImage, Referred, Samples};

/// Draws `image` into a `target`-sized working-space texture and reads it
/// back, as RGBA rows of linear values.
fn draw(
    gpu: &gpu::TestContext,
    image: &DecodedImage,
    target: [u32; 2],
    placement: Placement,
) -> Vec<[f32; 4]> {
    draw_all(gpu, image, target, Draw::plain(placement, None))
}

/// As [`draw`], for the frames that put down the minimap's thumbnail as well.
fn draw_all(
    gpu: &gpu::TestContext,
    image: &DecodedImage,
    target: [u32; 2],
    quads: Draw,
) -> Vec<[f32; 4]> {
    let mut layer = ImageLayer::new(&gpu.device, &gpu.queue, WORKING_FORMAT);
    let uploaded = layer
        .uploader(&gpu.device, &gpu.queue, gpu.capabilities)
        .run(image)
        .expect("the image uploads");
    layer.install(uploaded);
    draw_layer(gpu, &mut layer, target, quads)
}

/// Draws whatever `layer` holds into a `target`-sized texture and reads it
/// back.
fn draw_layer(
    gpu: &gpu::TestContext,
    layer: &mut ImageLayer,
    target: [u32; 2],
    quads: Draw,
) -> Vec<[f32; 4]> {
    draw_layer_as(gpu, layer, target, quads, &Display::default())
}

/// As [`draw_layer`], under `display` rather than the identity.
fn draw_layer_as(
    gpu: &gpu::TestContext,
    layer: &mut ImageLayer,
    target: [u32; 2],
    quads: Draw,
    display: &Display,
) -> Vec<[f32; 4]> {
    render_to(gpu, target, |encoder, view| {
        layer.prepare(
            &gpu.device,
            &gpu.queue,
            encoder,
            quads,
            [target[0] as f32, target[1] as f32],
            display,
        );
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("filter test"),
            color_attachments: &[Some(gpu::attachment(
                view,
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
            ))],
            ..Default::default()
        });
        layer.render(&mut pass);
    })
}

/// Runs `frame` — whatever it records into the encoder, and the pass it
/// opens on the view it is handed — into a `target`-sized working-space
/// texture, and reads the result back.
fn render_to(
    gpu: &gpu::TestContext,
    target: [u32; 2],
    frame: impl FnOnce(&mut wgpu::CommandEncoder, &wgpu::TextureView),
) -> Vec<[f32; 4]> {
    let texture = gpu::texture_2d(
        &gpu.device,
        "filter test target",
        target,
        WORKING_FORMAT,
        wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
    );
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

    // Readback rows are padded to the copy alignment, and trimmed below.
    let row = (target[0] as u64 * 8).div_ceil(256) * 256;
    let readback = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("filter test readback"),
        size: row * target[1] as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });

    let mut encoder = gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
    frame(&mut encoder, &view);
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row as u32),
                rows_per_image: Some(target[1]),
            },
        },
        wgpu::Extent3d {
            width: target[0],
            height: target[1],
            depth_or_array_layers: 1,
        },
    );
    gpu.queue.submit(Some(encoder.finish()));

    readback.map_async(wgpu::MapMode::Read, .., |result| {
        result.expect("the readback maps");
    });
    gpu.device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("the device finishes the frame");

    let mapped = readback.slice(..).get_mapped_range().expect("mapped");
    let mut pixels = Vec::with_capacity((target[0] * target[1]) as usize);
    for y in 0..target[1] as usize {
        let start = y * row as usize;
        let bytes = &mapped[start..start + target[0] as usize * 8];
        for texel in bytes.as_chunks::<8>().0 {
            let mut components = [0.0f32; 4];
            for (slot, pair) in components.iter_mut().zip(texel.as_chunks::<2>().0) {
                *slot = f16::from_bits(u16::from_le_bytes(*pair)).to_f32();
            }
            pixels.push(components);
        }
    }
    pixels
}

fn gray_u8(width: u32, height: u32, data: Vec<u8>) -> DecodedImage {
    gray(
        width,
        height,
        Samples::U8 {
            channels: Channels::Gray,
            data,
        },
    )
}

fn gray_f32(width: u32, height: u32, data: Vec<f32>) -> DecodedImage {
    gray(
        width,
        height,
        Samples::F32 {
            channels: Channels::Gray,
            data,
        },
    )
}

fn gray(width: u32, height: u32, samples: Samples) -> DecodedImage {
    DecodedImage {
        width,
        height,
        samples,
        color: ColorSpace::LINEAR_BT709,
        alpha: AlphaMode::Opaque,
        referred: Referred::Scene,
        exposure: None,
        nodata: None,
        gain_map: None,
        depth: None,
        opens_on: None,
        sensor: None,
        mosaic: false,
    }
}

/// The whole image, drawn to fill a target of `target` pixels.
fn whole(target: [u32; 2], image: &DecodedImage) -> Placement {
    Placement {
        x: 0.0,
        y: 0.0,
        width: target[0] as f32,
        height: target[1] as f32,
        zoom: target[0] as f32 / image.width as f32,
        upscale: Upscale::Nearest,
    }
}

/// The first component of the pixel at (`x`, `y`) in a `width`-wide readback.
fn at(pixels: &[[f32; 4]], width: usize, x: usize, y: usize) -> f32 {
    pixels[y * width + x][0]
}

fn close(a: f32, b: f32, tolerance: f32) -> bool {
    (a - b).abs() <= tolerance
}

/// The next frame of an animation is written into the texture the last one
/// has, and is what the next draw shows — through the coarse chain as well,
/// which was reduced from the old pixels and has to be built again.
#[test]
fn a_refilled_texture_draws_the_new_frame() {
    let Some(gpu) = gpu::test_context() else {
        return;
    };
    const SIZE: u32 = 64;
    let dark = gray_u8(SIZE, SIZE, vec![0; (SIZE * SIZE) as usize]);
    let bright = gray_u8(SIZE, SIZE, vec![255; (SIZE * SIZE) as usize]);

    let mut layer = ImageLayer::new(&gpu.device, &gpu.queue, WORKING_FORMAT);
    let upload = layer.uploader(&gpu.device, &gpu.queue, gpu.capabilities);
    layer.install(upload.run(&dark).expect("the image uploads"));
    // Sixteen to one builds the chain from the dark frame.
    let pixels = draw_layer(
        gpu,
        &mut layer,
        [4, 4],
        Draw::plain(whole([4, 4], &dark), None),
    );
    assert!(close(at(&pixels, 4, 1, 1), 0.0, 1e-3));

    assert!(
        layer
            .refill(&upload, &bright)
            .expect("the refill is accepted")
    );
    let pixels = draw_layer(
        gpu,
        &mut layer,
        [4, 4],
        Draw::plain(whole([4, 4], &bright), None),
    );
    assert!(
        close(at(&pixels, 4, 1, 1), 1.0, 1e-3),
        "got {}, expected the new frame through a rebuilt chain",
        at(&pixels, 4, 1, 1)
    );

    // A frame of another shape is not written into it.
    let other = gray_u8(SIZE / 2, SIZE, vec![0; (SIZE * SIZE / 2) as usize]);
    assert!(
        !layer
            .refill(&upload, &other)
            .expect("a mismatch is not an error")
    );
}

/// The claim minification rests on: an output pixel is the mean of exactly the
/// texels it covers, not a bilinear tap at its center.
/// Another of the file's images drawn in the picture's place — a depth map
/// a quarter of its size — is drawn from a texture of its own at its own
/// size; going back to the picture uploads nothing, the picture having been
/// held on the device, and a new picture lets what was held go.
#[test]
fn another_image_of_the_file_is_drawn_in_the_picture_s_place() {
    use crate::image::auxiliary::{Auxiliary, Showing};
    let Some(gpu) = gpu::test_context() else {
        return;
    };
    const SIZE: u32 = 8;
    let picture = gray_u8(SIZE, SIZE, vec![255; (SIZE * SIZE) as usize]);
    let depth = gray_u8(2, 2, vec![0, 85, 170, 255]);
    let showing = Showing::Auxiliary(Auxiliary::Depth);

    let mut layer = ImageLayer::new(&gpu.device, &gpu.queue, WORKING_FORMAT);
    let upload = layer.uploader(&gpu.device, &gpu.queue, gpu.capabilities);
    layer.install(upload.run(&picture).expect("the picture uploads"));
    layer
        .show(showing, || upload.run(&depth))
        .expect("the map uploads");

    // Placed as the view places it: the map over the same square, at its
    // own zoom.
    let pixels = draw_layer(
        gpu,
        &mut layer,
        [SIZE, SIZE],
        Draw::plain(whole([SIZE, SIZE], &depth), None),
    );
    let width = SIZE as usize;
    for (x, y, want) in [
        (1, 1, 0.0),
        (6, 1, 85.0 / 255.0),
        (1, 6, 170.0 / 255.0),
        (6, 6, 1.0),
    ] {
        let got = at(&pixels, width, x, y);
        assert!(close(got, want, 1e-3), "({x}, {y}): got {got}, want {want}");
    }

    layer
        .show(Showing::Picture, || panic!("the picture is held"))
        .expect("nothing to upload");
    let pixels = draw_layer(
        gpu,
        &mut layer,
        [SIZE, SIZE],
        Draw::plain(whole([SIZE, SIZE], &picture), None),
    );
    assert!(close(at(&pixels, width, 1, 1), 1.0, 1e-3), "the picture");
    layer
        .show(showing, || panic!("the map is held"))
        .expect("nothing to upload");

    // A new picture: nothing of the last file's is held.
    layer.install(upload.run(&picture).expect("the picture uploads"));
    let mut uploaded = false;
    layer
        .show(showing, || {
            uploaded = true;
            upload.run(&depth)
        })
        .expect("the map uploads");
    assert!(uploaded, "the new picture's map is its own");
}

#[test]
fn minification_averages_every_texel_it_covers() {
    let Some(gpu) = gpu::test_context() else {
        return;
    };
    let data: Vec<u8> = (0..16).map(|value| value * 16).collect();
    let image = gray_u8(4, 4, data.clone());

    let pixels = draw(gpu, &image, [1, 1], whole([1, 1], &image));
    let expected = data.iter().map(|v| *v as f32 / 255.0).sum::<f32>() / 16.0;
    assert!(
        close(pixels[0][0], expected, 1e-3),
        "got {}, expected the mean {expected}",
        pixels[0][0]
    );
}

/// A picture turned on screen is drawn as the same picture turned on the
/// CPU and drawn untouched: the vertex shader's corners are the decoders'
/// reading of the turn. At a whole zoom, texel for texel, and on a picture
/// with no symmetry to hide a wrong corner behind.
#[test]
fn a_turned_picture_draws_as_the_picture_turned() {
    let Some(gpu) = gpu::test_context() else {
        return;
    };
    let data: Vec<u8> = (0..6).map(|value| value * 40).collect();
    let image = gray_u8(3, 2, data);
    let mut turn = Turn::NONE;
    for _ in 0..4 {
        let turned = orient::apply(image.clone(), turn.orientation());
        let target = [turned.width, turned.height];
        let placement = whole(target, &turned);
        let mut quads = Draw::plain(placement, None);
        quads.turn = turn;
        assert_eq!(
            draw_all(gpu, &image, target, quads),
            draw(gpu, &turned, target, placement),
            "{turn:?}"
        );
        turn = turn.clockwise();
    }
}

/// Shrunk, the area filter reads each of the texture's axes against the
/// side of the quad it runs along: a picture on its side, twice as long as
/// it is wide, averages the same texels either way round.
#[test]
fn a_turned_picture_is_averaged_along_its_own_axes() {
    let Some(gpu) = gpu::test_context() else {
        return;
    };
    let (width, height) = (16, 8);
    let data: Vec<u8> = (0..width * height)
        .map(|index| ((index % width) * 13 + (index / width) * 7) as u8)
        .collect();
    let image = gray_u8(width, height, data);
    let turn = Turn::NONE.clockwise();
    let turned = orient::apply(image.clone(), turn.orientation());
    let target = [turned.width / 2, turned.height / 2];
    let placement = whole(target, &turned);
    let mut quads = Draw::plain(placement, None);
    quads.turn = turn;
    let ours = draw_all(gpu, &image, target, quads);
    let theirs = draw(gpu, &turned, target, placement);
    for (index, (a, b)) in ours.iter().zip(&theirs).enumerate() {
        assert!(
            close(a[0], b[0], 1e-3),
            "pixel {index}: {} against {}",
            a[0],
            b[0]
        );
    }
}

/// Two levels of the coarse chain, then the draw's own area filter, have to
/// come to the same thing as averaging the source directly. Sixteen to one is
/// the factor that forces the chain to be used at all.
#[test]
fn the_coarse_chain_agrees_with_a_direct_average() {
    let Some(gpu) = gpu::test_context() else {
        return;
    };
    const SIZE: u32 = 64;
    let data: Vec<u8> = (0..SIZE * SIZE).map(|index| (index % 251) as u8).collect();
    let image = gray_u8(SIZE, SIZE, data.clone());

    let pixels = draw(gpu, &image, [4, 4], whole([4, 4], &image));
    for block_y in 0..4usize {
        for block_x in 0..4usize {
            let mut total = 0.0f32;
            for y in 0..16usize {
                for x in 0..16usize {
                    let index = (block_y * 16 + y) * SIZE as usize + block_x * 16 + x;
                    total += data[index] as f32 / 255.0;
                }
            }
            let expected = total / 256.0;
            let got = at(&pixels, 4, block_x, block_y);
            assert!(
                close(got, expected, 2e-3),
                "block ({block_x}, {block_y}): got {got}, expected {expected}"
            );
        }
    }
}

/// The mean of the data in each of `blocks` by `blocks` blocks of a square
/// picture `data`, leaving out every sample equal to `sentinel`, and the
/// sentinel for a block with nothing else in it: what `image::resample`
/// makes of a thumbnail, and what a minified draw of a picture with a
/// sentinel has to show.
fn means_of_data(data: &[f32], side: usize, blocks: usize, sentinel: f32) -> Vec<f32> {
    let block = side / blocks;
    let mut means = Vec::with_capacity(blocks * blocks);
    for block_y in 0..blocks {
        for block_x in 0..blocks {
            let (mut total, mut count) = (0.0f32, 0usize);
            for y in block_y * block..(block_y + 1) * block {
                for x in block_x * block..(block_x + 1) * block {
                    let value = data[y * side + x];
                    if value != sentinel {
                        total += value;
                        count += 1;
                    }
                }
            }
            means.push(if count == 0 {
                sentinel
            } else {
                total / count as f32
            });
        }
    }
    means
}

/// A picture of thin lines on no data — a map of divides, of streams —
/// keeps its lines however far out it is drawn: each pixel is the mean of
/// the data under it, the sentinel left out, rather than the line averaged
/// into the sentinel around it until the window loses it. Where the pixel
/// covers no data it is the sentinel, as at full size. At a shrink the
/// draw's own filter does alone, at the levels of the chain exactly, and
/// between them, where the draw averages a level's means; the line's two
/// halves of different values, crossing blocks of the chain, say the mean
/// comes out weighted by how much of each block was data.
#[test]
fn a_shrunk_picture_leaves_its_no_data_out() {
    let Some(gpu) = gpu::test_context() else {
        return;
    };
    const SIDE: usize = 64;
    let mut codes = vec![0u8; SIDE * SIDE];
    for y in 0..SIDE {
        codes[y * SIDE + 5] = if y < 40 { 200 } else { 100 };
    }
    for (x, y) in [(40, 3), (41, 3), (50, 60), (20, 33)] {
        codes[y * SIDE + x] = 250;
    }
    let mut image = gray_u8(SIDE as u32, SIDE as u32, codes.clone());
    image.nodata = Some(0.0);
    let linear: Vec<f32> = codes.iter().map(|code| *code as f32 / 255.0).collect();

    for blocks in [32usize, 16, 4, 2, 1] {
        let target = [blocks as u32; 2];
        let pixels = draw(gpu, &image, target, whole(target, &image));
        let expected = means_of_data(&linear, SIDE, blocks, 0.0);
        for (index, (got, expected)) in pixels.iter().zip(&expected).enumerate() {
            assert!(
                close(got[0], *expected, 2e-3),
                "{blocks} to a side, pixel {index}: got {}, expected {expected}",
                got[0]
            );
        }
    }
}

/// A float picture's sentinel is left out as an integer one's is, matched
/// exactly, since its texels are the file's own values: a DEM's sea of
/// -9999 neither drags the coast down nor shows as anything but itself.
#[test]
fn a_float_picture_s_sentinel_is_left_out_exactly() {
    let Some(gpu) = gpu::test_context() else {
        return;
    };
    const SIDE: usize = 64;
    const SEA: f32 = -9999.0;
    let data: Vec<f32> = (0..SIDE * SIDE)
        .map(|index| {
            let (x, y) = (index % SIDE, index / SIDE);
            if x + y < 48 {
                0.25 + (x * 7 + y * 3) as f32 / 1000.0
            } else {
                SEA
            }
        })
        .collect();
    let mut image = gray_f32(SIDE as u32, SIDE as u32, data.clone());
    image.nodata = Some(SEA);

    for blocks in [16usize, 4] {
        let target = [blocks as u32; 2];
        let pixels = draw(gpu, &image, target, whole(target, &image));
        let expected = means_of_data(&data, SIDE, blocks, SEA);
        for (index, (got, expected)) in pixels.iter().zip(&expected).enumerate() {
            // The sea comes back through a half-float target, eight apart
            // out there.
            let tolerance = if *expected == SEA { 8.0 } else { 2e-3 };
            assert!(
                close(got[0], *expected, tolerance),
                "{blocks} to a side, pixel {index}: got {}, expected {expected}",
                got[0]
            );
        }
    }
}

/// Antialiased nearest has to stay nearest where it matters: at a whole-number
/// zoom every output pixel is a texel, with nothing blended in between.
#[test]
fn antialiased_nearest_is_exact_at_whole_zooms() {
    let Some(gpu) = gpu::test_context() else {
        return;
    };
    let image = gray_u8(2, 2, vec![0u8, 255, 255, 0]);

    let mut placement = whole([10, 10], &image);
    placement.upscale = Upscale::Nearest;
    let pixels = draw(gpu, &image, [10, 10], placement);

    for (index, pixel) in pixels.iter().enumerate() {
        let value = pixel[0];
        assert!(
            close(value, 0.0, 1e-3) || close(value, 1.0, 1e-3),
            "pixel ({}, {}) came out at {value}, between two texels at 5:1",
            index % 10,
            index / 10
        );
    }
    // And it is the right texel of the two, not merely a crisp one.
    assert!(close(at(&pixels, 10, 1, 1), 0.0, 1e-3));
    assert!(close(at(&pixels, 10, 8, 1), 1.0, 1e-3));
    assert!(close(at(&pixels, 10, 1, 8), 1.0, 1e-3));
    assert!(close(at(&pixels, 10, 8, 8), 0.0, 1e-3));
}

/// The case plain nearest gets wrong: at 4.5:1 the texel edge lands mid-pixel,
/// and that one pixel resolves it rather than having to pick a side.
#[test]
fn antialiased_nearest_resolves_an_edge_that_lands_mid_pixel() {
    let Some(gpu) = gpu::test_context() else {
        return;
    };
    let image = gray_u8(2, 2, vec![0u8, 255, 255, 0]);

    let mut placement = whole([9, 9], &image);
    placement.upscale = Upscale::Nearest;
    let pixels = draw(gpu, &image, [9, 9], placement);

    // Well inside a texel, still that texel.
    assert!(close(at(&pixels, 9, 1, 1), 0.0, 1e-3));
    assert!(close(at(&pixels, 9, 7, 1), 1.0, 1e-3));
    assert!(close(at(&pixels, 9, 1, 7), 1.0, 1e-3));
    // The middle pixel sits on the crossing of both edges, so it is the mean
    // of all four texels rather than whichever one won a rounding.
    assert!(
        close(at(&pixels, 9, 4, 4), 0.5, 5e-3),
        "got {}",
        at(&pixels, 9, 4, 4)
    );
}

/// Catmull-Rom is interpolating: a magnified texel center reproduces the texel
/// exactly, however its neighbors ring around it.
#[test]
fn bicubic_passes_texel_centers_through() {
    let Some(gpu) = gpu::test_context() else {
        return;
    };
    let image = gray_u8(2, 2, vec![0u8, 255, 255, 0]);

    let mut placement = whole([10, 10], &image);
    placement.upscale = Upscale::Bicubic;
    let pixels = draw(gpu, &image, [10, 10], placement);

    // At five-to-one, the center of texel 0 falls on the center of pixel 2 and
    // the center of texel 1 on that of pixel 7.
    assert!(close(at(&pixels, 10, 2, 2), 0.0, 2e-3));
    assert!(close(at(&pixels, 10, 7, 2), 1.0, 2e-3));
    assert!(close(at(&pixels, 10, 2, 7), 1.0, 2e-3));
}

/// Filtering straight alpha without multiplying it through first is what puts
/// a halo of a transparent texel's color along a hard edge. Here the
/// transparent half is green, and none of it may reach the result.
#[test]
fn a_transparent_texel_does_not_bleed_its_color() {
    let Some(gpu) = gpu::test_context() else {
        return;
    };
    let image = DecodedImage {
        width: 2,
        height: 1,
        samples: Samples::U8 {
            channels: Channels::Rgba,
            data: vec![255, 0, 0, 255, 0, 255, 0, 0],
        },
        color: ColorSpace::LINEAR_BT709,
        alpha: AlphaMode::Straight,
        referred: Referred::Scene,
        exposure: None,
        nodata: None,
        gain_map: None,
        depth: None,
        opens_on: None,
        sensor: None,
        mosaic: false,
    };

    let placement = Placement {
        x: 0.0,
        y: 0.0,
        width: 1.0,
        height: 1.0,
        zoom: 0.5,
        upscale: Upscale::Nearest,
    };
    let pixels = draw(gpu, &image, [1, 1], placement);

    // The target holds premultiplied color, so half coverage of opaque red
    // reads as half red, half alpha, and no green whatsoever.
    assert!(close(pixels[0][0], 0.5, 5e-3), "red: {:?}", pixels[0]);
    assert!(close(pixels[0][1], 0.0, 5e-3), "green: {:?}", pixels[0]);
    assert!(close(pixels[0][3], 0.5, 5e-3), "alpha: {:?}", pixels[0]);
}

/// The minimap's thumbnail is a second quad in the same pass, from the same
/// texture, and it is what decides whether the coarse chain is built: here
/// the view is at 1:1 and wants nothing of it, while the thumbnail is shrunk
/// sixteen to one and cannot be drawn without it.
#[test]
fn the_thumbnail_is_drawn_beside_the_view_and_builds_the_chain_it_needs() {
    let Some(gpu) = gpu::test_context() else {
        return;
    };
    const SIZE: u32 = 64;
    const THUMBNAIL: u32 = 4;
    let data: Vec<u8> = (0..SIZE * SIZE).map(|index| (index % 251) as u8).collect();
    let image = gray_u8(SIZE, SIZE, data.clone());

    let target = [SIZE + THUMBNAIL, SIZE + THUMBNAIL];
    let pixels = draw_all(
        gpu,
        &image,
        target,
        Draw {
            view: Placement {
                x: 0.0,
                y: 0.0,
                width: SIZE as f32,
                height: SIZE as f32,
                zoom: 1.0,
                upscale: Upscale::Nearest,
            },
            thumbnail: Some(Placement {
                x: SIZE as f32,
                y: SIZE as f32,
                width: THUMBNAIL as f32,
                height: THUMBNAIL as f32,
                zoom: THUMBNAIL as f32 / SIZE as f32,
                upscale: Upscale::Nearest,
            }),
            loupe: None,
            mark_clipped: false,
            headroom: Headroom::None,
            lift: None,
            turn: Turn::NONE,
        },
    );

    let width = target[0] as usize;
    // The view is untouched by the second draw: 1:1, texel for texel.
    for (x, y) in [(0usize, 0usize), (17, 5), (63, 63)] {
        let expected = data[y * SIZE as usize + x] as f32 / 255.0;
        let got = at(&pixels, width, x, y);
        assert!(close(got, expected, 2e-3), "view ({x}, {y}): {got}");
    }

    // And the thumbnail is the whole image averaged down, block by block.
    for block_y in 0..THUMBNAIL as usize {
        for block_x in 0..THUMBNAIL as usize {
            let mut total = 0.0f32;
            for y in 0..16usize {
                for x in 0..16usize {
                    let index = (block_y * 16 + y) * SIZE as usize + block_x * 16 + x;
                    total += data[index] as f32 / 255.0;
                }
            }
            let expected = total / 256.0;
            let got = at(
                &pixels,
                width,
                SIZE as usize + block_x,
                SIZE as usize + block_y,
            );
            assert!(
                close(got, expected, 2e-3),
                "thumbnail ({block_x}, {block_y}): got {got}, expected {expected}"
            );
        }
    }

    // Nothing was drawn in the corner neither of them covers.
    assert_eq!(at(&pixels, width, SIZE as usize + 1, 3), 0.0);
}

/// The loupe's glass is the image magnified about the point under the eye,
/// cut to its circle, and what is inside the circle is the glass alone: past
/// the picture's edge it is nothing, not the view that was drawn under it.
#[test]
fn the_loupe_is_cut_to_its_circle_and_replaces_what_is_under_it() {
    use super::Glass;

    let Some(gpu) = gpu::test_context() else {
        return;
    };
    const SIZE: u32 = 16;
    // A ramp across, so that a magnified pixel can be told from its neighbor.
    let data: Vec<u8> = (0..SIZE * SIZE)
        .map(|index| (index % SIZE * 16) as u8)
        .collect();
    let image = gray_u8(SIZE, SIZE, data.clone());

    // The view at 1:1 fills the target's left half; the glass magnifies the
    // texel at (4, 8) four times about (40, 20), with a radius of 12 — and so
    // runs past the view's right edge into the empty half.
    let target = [64u32, 40u32];
    let view = Placement {
        x: 0.0,
        y: 0.0,
        width: SIZE as f32,
        height: SIZE as f32,
        zoom: 1.0,
        upscale: Upscale::Nearest,
    };
    let center = [40.0, 20.0];
    let radius = 12.0;
    let under = [4.5, 8.5];
    let magnified = Placement {
        x: center[0] - under[0] * 4.0,
        y: center[1] - under[1] * 4.0,
        width: SIZE as f32 * 4.0,
        height: SIZE as f32 * 4.0,
        zoom: 4.0,
        upscale: Upscale::Nearest,
    };
    let pixels = draw_all(
        gpu,
        &image,
        target,
        Draw {
            view,
            thumbnail: None,
            loupe: Some(Glass {
                placement: magnified,
                center,
                radius,
            }),
            mark_clipped: false,
            headroom: Headroom::None,
            lift: None,
            turn: Turn::NONE,
        },
    );
    let width = target[0] as usize;
    let value = |x: u32| x as f32 * 16.0 / 255.0;

    // The view is untouched outside the circle.
    assert!(close(at(&pixels, width, 2, 2), value(2), 2e-3));
    assert!(close(at(&pixels, width, 15, 12), value(15), 2e-3));
    // Inside the circle the glass shows the texel under the eye at four
    // times the size: the four pixels about the center are all texel 4, and
    // four pixels along, texel 5.
    assert!(close(at(&pixels, width, 40, 20), value(4), 2e-3));
    assert!(close(at(&pixels, width, 39, 19), value(4), 2e-3));
    assert!(close(at(&pixels, width, 44, 20), value(5), 2e-3));
    assert!(close(at(&pixels, width, 36, 20), value(3), 2e-3));
    // Outside the circle, in the empty half, nothing is drawn.
    assert_eq!(pixels[20 * width + 60][3], 0.0);
    assert_eq!(pixels[2 * width + 40][3], 0.0);
    // And the circle's edge is where the radius says: a pixel well inside
    // is whole, and one well outside is nothing. Along a diagonal, where
    // the pixel centers fall short of and past the edge: (48, 12) is 11.34
    // from the center, in the band and whole; (49, 12) is 12.10 from it,
    // feathered to two fifths.
    assert_eq!(pixels[20 * width + 50][3], 1.0);
    assert_eq!(pixels[20 * width + 53][3], 0.0);
    assert_eq!(pixels[12 * width + 48][3], 1.0);
    assert!(close(pixels[12 * width + 49][3], 0.40, 2e-2));

    // A glass over the picture's edge: magnified about the last column, the
    // picture ends inside the circle, and past it the glass is nothing —
    // even over the view, which the glass replaces rather than blends with.
    let center = [12.0, 20.0];
    let under = [15.5, 8.5];
    let pixels = draw_all(
        gpu,
        &image,
        target,
        Draw {
            view,
            thumbnail: None,
            loupe: Some(Glass {
                placement: Placement {
                    x: center[0] - under[0] * 4.0,
                    y: center[1] - under[1] * 4.0,
                    ..magnified
                },
                center,
                radius,
            }),
            mark_clipped: false,
            headroom: Headroom::None,
            lift: None,
            turn: Turn::NONE,
        },
    );
    // The last texel fills the two pixels left of the center and the two
    // right of it, being magnified four times about its middle...
    assert!(close(at(&pixels, width, 11, 20), value(15), 2e-3));
    assert!(close(at(&pixels, width, 13, 20), value(15), 2e-3));
    // ...and past it, still inside the circle and over where the view was
    // drawn, there is nothing: not the view.
    assert_eq!(pixels[20 * width + 15][3], 0.0);
    assert_eq!(pixels[20 * width + 15][0], 0.0);
    // The band at the circle's edge, over the view, is the glass blended
    // over it. At (0, 20), 11.51 from the center, the glass shows texel 12
    // — twelve and a half pixels in from the last column's middle, at four
    // to a texel — feathered almost whole over the view's texel 0, which is
    // black: the color is the glass's, faded by exactly its coverage.
    let edge = pixels[20 * width];
    assert!(edge[3] > 0.95 && edge[3] < 1.0, "{edge:?}");
    assert!(close(edge[0], value(12) * edge[3], 2e-3), "{edge:?}");
}

/// Inside the glass but past the magnified picture's edge, the compositor
/// shows the backdrop alone, however the glass's edge — drawn blending —
/// left the view there.
#[test]
fn the_compositor_clears_the_glass_past_the_pictures_edge() {
    use super::Glass;

    let Some(gpu) = gpu::test_context() else {
        return;
    };
    // A row of white, as the view would have left it, under a glass whose
    // picture ends four pixels in.
    let width = 16u32;
    let colors = vec![[1.0f32, 1.0, 1.0]; width as usize];
    let halves: Vec<u8> = colors
        .iter()
        .flat_map(|[r, g, b]| [*r, *g, *b, 1.0])
        .flat_map(|value| f16::from_f32(value).to_le_bytes())
        .collect();
    let image = row_texture(gpu, WORKING_FORMAT, &halves, width);
    let ui = row_texture(gpu, UI_FORMAT, &vec![0u8; width as usize * 4], width);
    let mut composite = Composite::new(&gpu.device, WORKING_FORMAT);
    composite.bind_targets(&gpu.device, &image, &ui);
    let output = Output {
        format: WORKING_FORMAT,
        color_space: wgpu::SurfaceColorSpace::Srgb,
        encoding: Encoding::Srgb,
        label: "test",
        is_hdr: false,
    };
    let paint = UiPaint {
        primitives: Vec::new(),
        pixels_per_point: 1.0,
    };
    let display = Display::default();
    let placement = Placement {
        x: 0.0,
        y: 0.0,
        width: 4.0,
        height: 1.0,
        zoom: 1.0,
        upscale: Upscale::Nearest,
    };
    let glass = Glass {
        placement,
        center: [4.0, 0.5],
        radius: 6.0,
    };
    let scene = Scene {
        picture: Some(Draw {
            view: placement,
            thumbnail: None,
            loupe: Some(glass),
            mark_clipped: false,
            headroom: Headroom::None,
            lift: None,
            turn: Turn::NONE,
        }),
        display: &display,
        ui: &paint,
        scale: 1.0,
        backdrop: Backdrop {
            base: Color::rgb(0, 0, 0),
            alternate: Color::rgb(0, 0, 0),
            square: 8.0,
        },
        headroom: Headroom::None,
    };
    composite.prepare(
        &gpu.queue,
        &scene,
        false,
        &output,
        [Some(placement), None],
        Some(glass),
    );
    let pixels = render_to(gpu, [width, 1], |encoder, view| {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("composite test"),
            color_attachments: &[Some(gpu::attachment(
                view,
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
            ))],
            ..Default::default()
        });
        composite.render(&mut pass);
    });
    // Over the picture, inside the glass, the row shows; past the
    // picture's edge but still inside the glass, the black backdrop; and
    // past the glass, the row again.
    assert_eq!(pixels[2][0], 1.0);
    assert_eq!(pixels[6][0], 0.0);
    assert_eq!(pixels[9][0], 0.0);
    assert_eq!(pixels[12][0], 1.0);
}

/// The checkerboard shows in each of the three regions and nowhere else, the
/// last of them inside the glass's circle alone.
#[test]
fn the_checkerboard_shows_in_each_region_and_the_last_inside_the_glass() {
    use super::Glass;

    let Some(gpu) = gpu::test_context() else {
        return;
    };
    // Nothing drawn on either target, so that all there is is the backdrop.
    let width = 20u32;
    let image = row_texture(gpu, WORKING_FORMAT, &vec![0u8; width as usize * 8], width);
    let ui = row_texture(gpu, UI_FORMAT, &vec![0u8; width as usize * 4], width);
    let mut composite = Composite::new(&gpu.device, WORKING_FORMAT);
    composite.bind_targets(&gpu.device, &image, &ui);
    let output = Output {
        format: WORKING_FORMAT,
        color_space: wgpu::SurfaceColorSpace::Srgb,
        encoding: Encoding::Srgb,
        label: "test",
        is_hdr: false,
    };
    let paint = UiPaint {
        primitives: Vec::new(),
        pixels_per_point: 1.0,
    };
    let display = Display::default();
    let across = |x: f32, width: f32| Placement {
        x,
        y: 0.0,
        width,
        height: 1.0,
        zoom: 1.0,
        upscale: Upscale::Nearest,
    };
    let scene = Scene {
        picture: None,
        display: &display,
        ui: &paint,
        scale: 1.0,
        backdrop: Backdrop {
            base: Color::rgb(0, 0, 0),
            alternate: Color::rgb(255, 255, 255),
            square: 1.0,
        },
        headroom: Headroom::None,
    };
    composite.prepare(
        &gpu.queue,
        &scene,
        false,
        &output,
        [Some(across(0.0, 4.0)), Some(across(6.0, 2.0))],
        Some(Glass {
            placement: across(10.0, 10.0),
            center: [14.0, 0.5],
            radius: 2.0,
        }),
    );
    let pixels = render_to(gpu, [width, 1], |encoder, view| {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("composite test"),
            color_attachments: &[Some(gpu::attachment(
                view,
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
            ))],
            ..Default::default()
        });
        composite.render(&mut pass);
    });
    let lit: Vec<usize> = (0..width as usize)
        .filter(|&x| pixels[x][0] == 1.0)
        .collect();
    assert_eq!(lit, [1, 3, 7, 13, 15]);
}

/// A picture with a gain map: 32 wide, 8 high, a ramp across, and a map
/// half its size that asks for nothing on the left and two stops on the
/// right, with an offset either side of the product so that the offsets
/// are seen to be applied too.
fn gain_mapped() -> DecodedImage {
    use crate::image::gain_map::{GainMap, Lift};
    use std::sync::Arc;

    const WIDTH: u32 = 32;
    const HEIGHT: u32 = 8;
    let data: Vec<u8> = (0..WIDTH * HEIGHT)
        .flat_map(|index| {
            let x = index % WIDTH;
            [(x * 8) as u8, 128, (255 - x * 8) as u8]
        })
        .collect();
    let mut image = DecodedImage::new(
        WIDTH,
        HEIGHT,
        Samples::U8 {
            channels: Channels::Rgb,
            data,
        },
        ColorSpace::SRGB,
        AlphaMode::Opaque,
    );
    // `GainMapMetadata` is non-exhaustive, so it is built by amending the
    // defaults rather than by naming every field.
    let mut metadata = ultrahdr_rs::GainMapMetadata::default();
    metadata.gain_map_max = [2.0; 3];
    metadata.gain_map_min = [0.0; 3];
    metadata.gamma = [1.0; 3];
    metadata.base_offset = [0.015625; 3];
    metadata.alternate_offset = [0.01; 3];
    metadata.alternate_hdr_headroom = 2.0;
    image.gain_map = Some(Arc::new(GainMap {
        width: WIDTH / 2,
        height: HEIGHT / 2,
        channels: 1,
        data: crate::image::gain_map::Data::Codes(
            (0..WIDTH / 2 * HEIGHT / 2)
                .map(|index| {
                    if index % (WIDTH / 2) < WIDTH / 4 {
                        0
                    } else {
                        255
                    }
                })
                .collect(),
        ),
        lift: Lift::Iso(metadata),
    }));
    image
}

/// A raw's development with its profile beside it: 32 wide, 8 high, a ramp
/// across in sixteen bits of linear Rec. 2020, and a map of ratios its own
/// size, a channel each, lifting the left half and darkening the right as
/// a profile's local tone map does.
fn profiled() -> DecodedImage {
    use crate::image::gain_map::{Data, GainMap, Lift, Profile};
    use std::sync::Arc;

    const WIDTH: u32 = 32;
    const HEIGHT: u32 = 8;
    let data: Vec<u16> = (0..WIDTH * HEIGHT)
        .flat_map(|index| {
            let x = index % WIDTH;
            [(x * 2000) as u16, 1000, (65535 - x * 2000) as u16]
        })
        .collect();
    let mut image = DecodedImage::new(
        WIDTH,
        HEIGHT,
        Samples::U16 {
            channels: Channels::Rgb,
            data,
        },
        ColorSpace {
            transfer: Transfer::Linear,
            primaries: Primaries::Bt2020,
        },
        AlphaMode::Opaque,
    );
    let ratios = (0..WIDTH * HEIGHT)
        .flat_map(|index| {
            let lift = if index % WIDTH < WIDTH / 2 { 8.0 } else { 0.5 };
            [lift, lift * 1.5, lift * 0.75].map(f16::from_f32)
        })
        .collect();
    image.gain_map = Some(Arc::new(GainMap {
        width: WIDTH,
        height: HEIGHT,
        channels: 3,
        data: Data::Ratios(ratios),
        lift: Lift::Profile(Profile {
            baseline: 3.0,
            table: None,
            curve: None,
            range: [-1.415, 3.585],
            to_curve: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        }),
    }));
    image
}

/// The shader lifts the picture through the same map and the same table
/// the readout reads it through: at a weight, every texel drawn 1:1 is
/// what `DecodedImage::sample` says it is; at no weight it is the base;
/// and the weight is changed on the picture already on the device. A map
/// of codes is read at any weight, and a raw's profile, a map of ratios,
/// on and off and on again.
#[test]
fn the_lift_on_the_device_agrees_with_the_readout() {
    let Some(gpu) = gpu::test_context() else {
        return;
    };
    for (image, weights) in [
        (gain_mapped(), &[1.0f32, 0.0, 0.5][..]),
        (profiled(), &[1.0, 0.0, 1.0][..]),
    ] {
        the_lift_on_the_device_agrees_at(gpu, &image, weights);
    }
}

fn the_lift_on_the_device_agrees_at(gpu: &gpu::TestContext, image: &DecodedImage, weights: &[f32]) {
    let map = image.gain_map.as_ref().unwrap();
    let target = [image.width, image.height];

    let mut layer = ImageLayer::new(&gpu.device, &gpu.queue, WORKING_FORMAT);
    let uploaded = layer
        .uploader(&gpu.device, &gpu.queue, gpu.capabilities)
        .run(image)
        .expect("the image uploads");
    layer.install(uploaded);

    for &weight in weights {
        let table = map.table(weight);
        let mut quads = Draw::plain(whole(target, image), None);
        quads.lift = Some(&table);
        let pixels = draw_layer(gpu, &mut layer, target, quads);
        for y in 0..image.height {
            for x in 0..image.width {
                let expected = image.sample(x, y, Some(&table)).unwrap();
                let got = pixels[(y * image.width + x) as usize];
                // Relative: the device's hardware sRGB decode of the base
                // is a few parts in a thousand from the CPU's, and the lift
                // multiplies the difference along with the value.
                for (channel, (got, want)) in got.iter().zip(expected.color()).enumerate() {
                    assert!(
                        close(*got, *want, 5e-3 * want.abs().max(1.0)),
                        "weight {weight} at ({x}, {y}) channel {channel}: got {got}, expected {want}",
                    );
                }
            }
        }
    }
}

/// The coarse chain is reduced from lifted light, so a minified draw of a
/// lifted picture is the average of the lifted texels — and it is built
/// again when the weight changes, or the old lift would stay on screen at
/// every zoom past the chain's first level. A raw's profile is reduced the
/// same way, switched on and off.
#[test]
fn the_coarse_chain_is_reduced_from_lifted_light() {
    let Some(gpu) = gpu::test_context() else {
        return;
    };
    for image in [gain_mapped(), profiled()] {
        the_coarse_chain_is_reduced_from(gpu, &image);
    }
}

fn the_coarse_chain_is_reduced_from(gpu: &gpu::TestContext, image: &DecodedImage) {
    let map = image.gain_map.as_ref().unwrap();
    // Sixteen to one across: 32 wide to 2, 8 high to 1 — wide enough to
    // force the chain.
    let target = [2, 1];
    let placement = Placement {
        x: 0.0,
        y: 0.0,
        width: 2.0,
        height: 1.0,
        zoom: 1.0 / 16.0,
        upscale: Upscale::Nearest,
    };

    let mut layer = ImageLayer::new(&gpu.device, &gpu.queue, WORKING_FORMAT);
    let uploaded = layer
        .uploader(&gpu.device, &gpu.queue, gpu.capabilities)
        .run(image)
        .expect("the image uploads");
    layer.install(uploaded);

    for weight in [0.0f32, 1.0] {
        let table = map.table(weight);
        let mut quads = Draw::plain(placement, None);
        quads.lift = Some(&table);
        let pixels = draw_layer(gpu, &mut layer, target, quads);
        for block in 0..2u32 {
            let mut total = [0.0f32; 3];
            for y in 0..image.height {
                for x in block * 16..block * 16 + 16 {
                    let sample = image.sample(x, y, Some(&table)).unwrap();
                    for (sum, value) in total.iter_mut().zip(sample.color()) {
                        *sum += value;
                    }
                }
            }
            let got = pixels[block as usize];
            for (channel, (got, sum)) in got.iter().zip(total).enumerate() {
                let expected = sum / (16.0 * image.height as f32);
                assert!(
                    close(*got, expected, 4e-3),
                    "weight {weight} block {block} channel {channel}: got {got}, expected {expected}"
                );
            }
        }
    }
}

/// A false color on the device is the readout's: every ramp, drawn over a
/// gray sweep through and past the window, is `Colormap::color` of the
/// windowed value — including the ends, which out-of-window values take.
/// Gray on light is no ramp at all: the windowed value itself, unclamped,
/// left for the compositor's curve to clip. On a measurement it is a ramp
/// like the others, and the gray ramp clips at its ends.
#[test]
fn the_false_color_on_the_device_is_the_readouts() {
    let Some(gpu) = gpu::test_context() else {
        return;
    };
    const WIDTH: u32 = 300;
    let values: Vec<f32> = (0..WIDTH)
        .map(|index| index as f32 / (WIDTH - 1) as f32 * 1.2 - 0.1)
        .collect();
    let image = gray_f32(WIDTH, 1, values.clone());
    let target = [WIDTH, 1];

    let mut layer = ImageLayer::new(&gpu.device, &gpu.queue, WORKING_FORMAT);
    let uploaded = layer
        .uploader(&gpu.device, &gpu.queue, gpu.capabilities)
        .run(&image)
        .expect("the image uploads");
    layer.install(uploaded);

    for map in Colormap::ALL {
        let mut display = Display::default();
        display.set_colormap(map, true);
        let pixels = draw_layer_as(
            gpu,
            &mut layer,
            target,
            Draw::plain(whole(target, &image), None),
            &display,
        );
        for (x, value) in values.iter().enumerate() {
            let expected = if map == Colormap::Gray {
                [*value; 3]
            } else {
                map.color(*value)
            };
            let got = pixels[x];
            for (channel, (got, want)) in got.iter().zip(expected).enumerate() {
                assert!(
                    close(*got, want, 2e-3),
                    "{} at {value}: channel {channel} got {got}, expected {want}",
                    map.label()
                );
            }
        }
    }

    let mut measurement = image.clone();
    measurement.referred = Referred::Measured;
    let stats = Stats::scan(&measurement);
    for map in Colormap::ALL {
        let mut display = Display::for_image_with(&measurement, &stats, Startup::default());
        display.set_displayed_bounds(0.0, 1.0);
        display.set_colormap(map, true);
        assert_eq!(display.ramp(true), Some(map));
        let pixels = draw_layer_as(
            gpu,
            &mut layer,
            target,
            Draw::plain(whole(target, &image), None),
            &display,
        );
        for (x, value) in values.iter().enumerate() {
            let expected = map.color(*value);
            let got = pixels[x];
            for (channel, (got, want)) in got.iter().zip(expected).enumerate() {
                assert!(
                    close(*got, want, 2e-3),
                    "{} on a measurement at {value}: channel {channel} got {got}, expected {want}",
                    map.label()
                );
            }
        }
    }
}

/// A one-row picture of linear float color in `primaries`, one pixel per
/// entry of `pixels`, as a raw or a wide-gamut file arrives.
fn rgb_f32_row(pixels: &[[f32; 3]], primaries: Primaries) -> DecodedImage {
    DecodedImage {
        width: pixels.len() as u32,
        height: 1,
        samples: Samples::F32 {
            channels: Channels::Rgb,
            data: pixels.iter().flatten().copied().collect(),
        },
        color: ColorSpace {
            transfer: Transfer::Linear,
            primaries,
        },
        alpha: AlphaMode::Opaque,
        referred: Referred::Display,
        exposure: None,
        nodata: None,
        gain_map: None,
        depth: None,
        opens_on: None,
        sensor: None,
        mosaic: false,
    }
}

/// The marks on clipped pixels paint a pixel any channel of which the window
/// has taken to white or to black, in the working space's channels: a sun
/// whose red has gone while its green has not is marked, and so is a vivid
/// Rec. 2020 red the file never clipped, whose red is above one once
/// carried into BT.709 — which is what a surface that stops at white makes
/// of it. Off, nothing is painted; under a curve, white is not being
/// clipped and only black is marked.
///
/// Every color is one texel with different neighbors, drawn at 1:1 and
/// magnified through the bicubic filter, and each is marked or not by its
/// own value: the mark is the texel's under the pixel, not the filter's
/// blend, which lands a hair off the bound.
#[test]
fn the_marks_paint_a_pixel_any_channel_of_which_has_reached_an_end() {
    let Some(gpu) = gpu::test_context() else {
        return;
    };
    let colors: [[f32; 3]; 5] = [
        [1.0, 0.3, 0.3],
        [0.5, 0.0, 0.5],
        [0.95, 0.05, 0.05],
        [0.5, 0.5, 0.5],
        [1.0, 1.0, 1.0],
    ];
    let image = rgb_f32_row(&colors, Primaries::Bt2020);
    let mut layer = ImageLayer::new(&gpu.device, &gpu.queue, WORKING_FORMAT);
    let uploaded = layer
        .uploader(&gpu.device, &gpu.queue, gpu.capabilities)
        .run(&image)
        .expect("the image uploads");
    layer.install(uploaded);

    // What each color is on screen with nothing marked: the file's color
    // carried into the working space.
    let matrix = Primaries::Bt2020.to_bt709();
    let plain: Vec<[f32; 3]> = colors
        .iter()
        .map(|color| matrix.map(|row| row.iter().zip(color).map(|(m, c)| m * c).sum()))
        .collect();
    let [white, black] = shader_codes::MARKS;

    // Each texel drawn `zoom` pixels wide, and the middle pixel of each read
    // back: at 1:1 the pixel itself, magnified the pixel over the texel's
    // center, which bicubic passes through.
    let mut draw = |zoom: u32, upscale: Upscale, mark_clipped: bool, display: &Display| {
        let target = [colors.len() as u32 * zoom, 1];
        let pixels = draw_layer_as(
            gpu,
            &mut layer,
            target,
            Draw {
                mark_clipped,
                ..Draw::plain(
                    Placement {
                        upscale,
                        ..whole(target, &image)
                    },
                    None,
                )
            },
            display,
        );
        (0..colors.len())
            .map(|index| pixels[index * zoom as usize + zoom as usize / 2])
            .collect::<Vec<_>>()
    };
    let check = |got: &[[f32; 4]], want: &[[f32; 3]], case: &str| {
        for (index, (got, want)) in got.iter().zip(want).enumerate() {
            for (channel, (got, want)) in got.iter().zip(want).enumerate() {
                assert!(
                    close(*got, *want, 2e-3),
                    "{case}, color {index} channel {channel}: got {got}, expected {want}"
                );
            }
        }
    };

    for (zoom, upscale) in [(1, Upscale::Nearest), (3, Upscale::Bicubic)] {
        let case = format!("{}x {upscale:?}", zoom);

        let marked = draw(zoom, upscale, true, &Display::default());
        check(
            &marked,
            &[white, black, white, plain[3], white],
            &format!("{case} marked"),
        );

        let unmarked = draw(zoom, upscale, false, &Display::default());
        check(&unmarked, &plain, &format!("{case} unmarked"));

        // A curve rolls the highlights off rather than clipping them, so
        // white is not marked; the shadows still are — and the vivid red,
        // whose BT.709 green is below zero as well, wears the blue of that
        // now that its red is not being lost.
        let mut curved = Display::default();
        curved.set_tone_map(ToneMap::Neutral, false);
        let curved = draw(zoom, upscale, true, &curved);
        check(
            &curved,
            &[plain[0], black, black, plain[3], plain[4]],
            &format!("{case} curved"),
        );
    }
}

/// Below 1:1 a pixel is many texels, and it wears the marks by the share of
/// them that are at an end — as the picture would come out if every texel
/// were painted first and the picture then shrunk — read from the marks'
/// own coarse chain: a run of crushed texels stays whole blue, a run of
/// plain ones stays plain, and a pixel half over each is half blue over the
/// pixel's own average of the two, where a test on that average would have
/// found no end under it at all.
/// Eight texels to the pixel, so the draw reads the chain's first level and
/// averages two of its texels, both paths exercised. Then the black point
/// is raised to the plain gray, and the marks follow the window: the plain
/// runs are crushed now, and marked so on the next draw.
#[test]
fn the_marks_below_one_to_one_are_the_share_of_the_texels_at_an_end() {
    let Some(gpu) = gpu::test_context() else {
        return;
    };
    const PER_PIXEL: usize = 8;
    let crushed = [0.5, 0.0, 0.5];
    let plain = [0.5, 0.5, 0.5];
    let blown = [1.0, 0.3, 0.3];
    let runs: [[[f32; 3]; PER_PIXEL]; 5] = [
        [crushed; PER_PIXEL],
        [plain; PER_PIXEL],
        [
            crushed, crushed, crushed, crushed, plain, plain, plain, plain,
        ],
        [blown; PER_PIXEL],
        [plain; PER_PIXEL],
    ];
    let pixels: Vec<[f32; 3]> = runs.iter().flatten().copied().collect();
    let image = rgb_f32_row(&pixels, Primaries::Bt2020);
    let target = [runs.len() as u32, 1];

    let matrix = Primaries::Bt2020.to_bt709();
    let shown = |color: [f32; 3]| -> [f32; 3] {
        matrix.map(|row| row.iter().zip(color).map(|(m, c)| m * c).sum())
    };
    let [white, black] = shader_codes::MARKS;
    let half: [f32; 3] = std::array::from_fn(|i| {
        let average = 0.5 * shown(crushed)[i] + 0.5 * shown(plain)[i];
        0.5 * average + 0.5 * black[i]
    });
    let want = [black, shown(plain), half, white, shown(plain)];

    let mut layer = ImageLayer::new(&gpu.device, &gpu.queue, WORKING_FORMAT);
    let uploaded = layer
        .uploader(&gpu.device, &gpu.queue, gpu.capabilities)
        .run(&image)
        .expect("the image uploads");
    layer.install(uploaded);
    let quads = Draw {
        mark_clipped: true,
        ..Draw::plain(whole(target, &image), None)
    };
    let check = |got: &[[f32; 4]], want: &[[f32; 3]; 5], case: &str| {
        for (x, (got, want)) in got.iter().zip(want).enumerate() {
            for (channel, (got, want)) in got.iter().zip(want).enumerate() {
                assert!(
                    close(*got, *want, 3e-3),
                    "{case}, pixel {x} channel {channel}: got {got}, expected {want}"
                );
            }
        }
    };

    let got = draw_layer_as(gpu, &mut layer, target, quads, &Display::default());
    check(&got, &want, "as stored");

    // Black at the plain gray: every plain texel is at the window's foot,
    // and the blown run's red is still at its head.
    let mut raised = Display::default();
    raised.set_window(0.5, 1.0);
    let got = draw_layer_as(gpu, &mut layer, target, quads, &raised);
    check(
        &got,
        &[black, black, black, white, black],
        "black point raised",
    );
}

/// The marks' chain is written into the textures it has when the window
/// changes, rather than made again. Drawn far enough out to read a level
/// reduced from the marks' own first level — sixty-four texels to the
/// pixel, the chain's third — under one window and then another, a layer
/// shows the second window's marks exactly as a layer that never saw the
/// first does: the same pixels out of a rewrite as out of a build.
#[test]
fn the_marks_written_again_under_another_window_are_that_windows() {
    let Some(gpu) = gpu::test_context() else {
        return;
    };
    const PER_PIXEL: usize = 64;
    // A ramp of grays from 0.2 to 0.8 under each pixel, so that each window
    // below takes a different share of them to an end.
    let pixels: Vec<[f32; 3]> = (0..PER_PIXEL * 3)
        .map(|i| {
            let value = 0.2 + (i % 16) as f32 / 15.0 * 0.6;
            [value, value, value]
        })
        .collect();
    let image = rgb_f32_row(&pixels, Primaries::Bt709);
    let target = [3, 1];
    let quads = Draw {
        mark_clipped: true,
        ..Draw::plain(whole(target, &image), None)
    };
    let mut wide = Display::default();
    wide.set_window(0.3, 0.7);
    let mut narrow = Display::default();
    narrow.set_window(0.45, 0.55);

    let fresh = |display: &Display| {
        let mut layer = ImageLayer::new(&gpu.device, &gpu.queue, WORKING_FORMAT);
        let uploaded = layer
            .uploader(&gpu.device, &gpu.queue, gpu.capabilities)
            .run(&image)
            .expect("the image uploads");
        layer.install(uploaded);
        let got = draw_layer_as(gpu, &mut layer, target, quads, display);
        (layer, got)
    };

    let (mut layer, under_wide) = fresh(&wide);
    let rewritten = draw_layer_as(gpu, &mut layer, target, quads, &narrow);
    let (_, built) = fresh(&narrow);

    assert_ne!(
        under_wide, rewritten,
        "the narrower window marks more of the ramp"
    );
    for (x, (got, want)) in rewritten.iter().zip(&built).enumerate() {
        for (channel, (got, want)) in got.iter().zip(want).enumerate() {
            assert!(
                close(*got, *want, 1e-5),
                "pixel {x} channel {channel}: rewritten {got}, built {want}"
            );
        }
    }
}

/// A one-row texture in `format`, holding `texels` — written as the
/// working format's halves, or as the interface target's bytes.
fn row_texture(
    gpu: &gpu::TestContext,
    format: wgpu::TextureFormat,
    bytes: &[u8],
    width: u32,
) -> wgpu::TextureView {
    let size = wgpu::Extent3d {
        width,
        height: 1,
        depth_or_array_layers: 1,
    };
    let texture = gpu::texture_2d(
        &gpu.device,
        "composite test source",
        [width, 1],
        format,
        wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
    );
    gpu.queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        bytes,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(bytes.len() as u32),
            rows_per_image: Some(1),
        },
        size,
    );
    texture.create_view(&wgpu::TextureViewDescriptor::default())
}

/// Composites a row of opaque linear `colors`, as the image layer would
/// have left them, with nothing drawn by the interface and a black
/// backdrop, under `display` on a surface with `headroom`, out to
/// `encoding`; and reads the row back.
fn composited(
    gpu: &gpu::TestContext,
    colors: &[[f32; 3]],
    display: &Display,
    gray: bool,
    headroom: Headroom,
    encoding: Encoding,
) -> Vec<[f32; 4]> {
    let width = colors.len() as u32;
    let halves: Vec<u8> = colors
        .iter()
        .flat_map(|[r, g, b]| [*r, *g, *b, 1.0])
        .flat_map(|value| f16::from_f32(value).to_le_bytes())
        .collect();
    let image = row_texture(gpu, WORKING_FORMAT, &halves, width);
    let ui = row_texture(gpu, UI_FORMAT, &vec![0u8; width as usize * 4], width);

    let mut composite = Composite::new(&gpu.device, WORKING_FORMAT);
    composite.bind_targets(&gpu.device, &image, &ui);
    let output = Output {
        format: WORKING_FORMAT,
        color_space: wgpu::SurfaceColorSpace::Srgb,
        encoding,
        label: "test",
        is_hdr: false,
    };
    let paint = UiPaint {
        primitives: Vec::new(),
        pixels_per_point: 1.0,
    };
    let scene = Scene {
        picture: Some(Draw {
            view: Placement {
                x: 0.0,
                y: 0.0,
                width: width as f32,
                height: 1.0,
                zoom: 1.0,
                upscale: Upscale::Nearest,
            },
            thumbnail: None,
            loupe: None,
            mark_clipped: false,
            headroom,
            lift: None,
            turn: Turn::NONE,
        }),
        display,
        ui: &paint,
        scale: 1.0,
        backdrop: Backdrop {
            base: Color::rgb(0, 0, 0),
            alternate: Color::rgb(0, 0, 0),
            square: 8.0,
        },
        headroom,
    };
    composite.prepare(&gpu.queue, &scene, gray, &output, [None, None], None);
    render_to(gpu, [width, 1], |encoder, view| {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("composite test"),
            color_attachments: &[Some(gpu::attachment(
                view,
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
            ))],
            ..Default::default()
        });
        composite.render(&mut pass);
    })
}

/// A sweep of colors through the shadows, past white and below black, with
/// the channels apart so that the curve's desaturation has something to do.
fn sweep() -> Vec<[f32; 3]> {
    (0..64)
        .map(|index| {
            let t = index as f32 / 63.0;
            [t * 1.6 - 0.05, t * 1.2 - 0.1, t * 0.9]
        })
        .collect()
}

/// The tone curve on the device is the readout's: over a sweep past white,
/// every curve on every surface comes out as `ToneMap::apply` says — and a
/// false color holds the curve at a clip, whatever was asked for, as
/// `Display::curve_on` says.
#[test]
fn the_tone_curve_on_the_device_is_the_readouts() {
    let Some(gpu) = gpu::test_context() else {
        return;
    };
    let colors = sweep();
    let cases = [
        (ToneMap::None, Headroom::None, Colormap::Gray, false),
        (ToneMap::None, Headroom::Above, Colormap::Gray, false),
        (ToneMap::Neutral, Headroom::None, Colormap::Gray, false),
        (ToneMap::Neutral, Headroom::Above, Colormap::Gray, false),
        (ToneMap::Neutral, Headroom::Above, Colormap::Viridis, true),
        (ToneMap::Neutral, Headroom::Above, Colormap::Viridis, false),
    ];
    for (tone_map, headroom, colormap, gray) in cases {
        let mut display = Display::default();
        display.set_tone_map(tone_map, true);
        display.set_colormap(colormap, true);
        let pixels = composited(
            gpu,
            &colors,
            &display,
            gray,
            headroom,
            Encoding::ScRgbLinear,
        );
        let (curve, room) = display.curve_on(gray, headroom);
        for (color, got) in colors.iter().zip(&pixels) {
            let expected = curve.apply(*color, room);
            for (channel, (got, want)) in got.iter().zip(expected).enumerate() {
                assert!(
                    close(*got, want, 3e-3),
                    "{tone_map:?} on {headroom:?}, {} on gray {gray}, {color:?} channel {channel}: got {got}, expected {want}",
                    colormap.label()
                );
            }
        }
    }
}

/// An HDR10 surface takes the PQ curve the transfer functions define: over
/// a gray sweep, which the gamut conversion leaves alone, the device
/// encodes what `Transfer::Pq.to_encoded` does.
#[test]
fn the_pq_encoding_on_the_device_is_the_transfers() {
    let Some(gpu) = gpu::test_context() else {
        return;
    };
    let colors: Vec<[f32; 3]> = (0..64)
        .map(|index| [index as f32 / 63.0 * 2.0; 3])
        .collect();
    let display = Display::default();
    let pixels = composited(gpu, &colors, &display, false, Headroom::Above, Encoding::Pq);
    for (color, got) in colors.iter().zip(&pixels) {
        let expected = Transfer::Pq.to_encoded(color[0]);
        for (channel, got) in got[..3].iter().enumerate() {
            assert!(
                close(*got, expected, 2e-3),
                "{} channel {channel}: got {got}, expected {expected}",
                color[0]
            );
        }
    }
}

/// The minimap's thumbnail is drawn over the loupe's glass where the two
/// meet: the map stays readable in its corner, and the loupe is the thing
/// that moves.
#[test]
fn the_thumbnail_is_drawn_over_the_glass() {
    use super::Glass;

    let Some(gpu) = gpu::test_context() else {
        return;
    };
    const SIZE: u32 = 16;
    // Dark on the left, bright on the right.
    let data: Vec<u8> = (0..SIZE * SIZE)
        .map(|index| if index % SIZE < 8 { 0 } else { 255 })
        .collect();
    let image = gray_u8(SIZE, SIZE, data);
    let target = [64u32, 64u32];
    let plain = |x: f32, y: f32| Placement {
        x,
        y,
        width: SIZE as f32,
        height: SIZE as f32,
        zoom: 1.0,
        upscale: Upscale::Nearest,
    };
    // The glass magnifies a dark texel about (20, 50), and the thumbnail
    // sits in the bottom-left corner under half of it.
    let center = [20.0, 50.0];
    let magnified = Placement {
        x: center[0] - 2.5 * 4.0,
        y: center[1] - 8.5 * 4.0,
        width: SIZE as f32 * 4.0,
        height: SIZE as f32 * 4.0,
        zoom: 4.0,
        upscale: Upscale::Nearest,
    };
    let pixels = draw_all(
        gpu,
        &image,
        target,
        Draw {
            view: plain(0.0, 0.0),
            thumbnail: Some(plain(0.0, 48.0)),
            loupe: Some(Glass {
                placement: magnified,
                center,
                radius: 12.0,
            }),
            mark_clipped: false,
            headroom: Headroom::None,
            lift: None,
            turn: Turn::NONE,
        },
    );
    // Inside both, the thumbnail's bright column shows, not the glass's
    // dark texel; inside the glass alone, the glass.
    assert_eq!(at(&pixels, 64, 12, 52), 1.0);
    assert_eq!(at(&pixels, 64, 20, 44), 0.0);
}
