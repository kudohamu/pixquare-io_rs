use std::io::{BufReader, Read, Write};

use flate2::{Compression, bufread::DeflateEncoder, read::DeflateDecoder};
use half::f16;
use msgw3c::{Blend, batch_blend_with_in_place, composite::PorterDuff};
use nom::{
  Parser,
  bytes::complete::take,
  combinator::map,
  error::ErrorKind::{self},
  multi::many0,
  number::complete::{le_f32, le_f64, le_i16, le_i32, le_u8, le_u16, le_u32, le_u64},
};

use crate::{
  combinator::{
    argb_color, array_type, blend_mode, bool, compressed_color_bytes, coordinate, corners,
    dumb_string, float16, option_set_u8, rect, size, string, type_n,
  },
  composite_type::{
    AnimationDirection, ArgbColor, Axis, BlendMode, ColorDepth, ColorSpace, Coordinate, Corners,
    Curve, CustomDataType, EntryType, FlipAxes, FxType, GuideLineType, ModifierType,
    PaletteOrganizationType, ProcessorType, Rect, Size, SymmetryType, Tone,
  },
  effect::{copy_pixel, move_pixel_from_index, smoothstep, wrapping_move_pixels_from_index},
  error::{ArtworkOperationError, MarshalError, PMResult, PPResult, ParseError},
  marshaler::Marshal,
  morphology::{get_bounding_rect, hit_or_miss, inside_gradient, outside_gradient},
  primitive_type::{DumbString, OptionSet, TypeN},
  processing::{
    adjust_intensity, adjust_threshold, apply_gaussian_blur, create_bloom_difference,
    create_bloom_source,
  },
  utility_type::{LayerVisibility, RenderPlan},
  writer::{CountingWrite, CountingWriter},
};

const ZLIB_DEFAULT_HEADER: [u8; 2] = [0x78, 0x9C];

trait ModelMarshal {
  type Header: Marshal;
  const HEADER_SIZE: usize;

  fn write_data<W: CountingWrite>(&self, w: &mut W) -> PMResult<Self::Header>;
}

impl<T: ModelMarshal> Marshal<()> for T {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    let mut data_buf = CountingWriter::new(Vec::<u8>::new());
    let mut header_buf = vec![0u8; Self::HEADER_SIZE];
    let mut header_writer = &mut header_buf[..];

    let header = self.write_data(&mut data_buf)?;
    header.marshal(&mut header_writer)?;

    w.write_all(&header_buf)?;
    w.write_all(&data_buf.inner)?;

    Ok(())
  }
}

/// Header data of CustomData.
/// 16 bytes
/// <https://docs.pixquare.art/pixquare-file/binary-specs#header-16-bytes>
#[derive(Debug)]
struct CustomDataHeader {
  /// Total size of this model.
  data_size: u64,
  /// Data type.
  data_type: CustomDataType,
}

impl CustomDataHeader {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, input) = take(16usize).parse(input)?;

    let (_input, (data_size, data_type)) = (le_u64, map(le_u8, |b| b.into())).parse(input)?;

    Ok((
      rest,
      Self {
        data_size,
        data_type,
      },
    ))
  }
}

impl Marshal for CustomDataHeader {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    self.data_size.marshal(w)?;
    self.data_type.marshal(w)?;

    Ok(())
  }
}

/// Content data of string for CustomData.
#[derive(Debug, Clone)]
pub struct CustomDataStringContent {
  pub content: String,
  remaining_data: Vec<u8>,
}

impl<'a> CustomDataStringContent {
  fn parser(
    data_size: usize,
  ) -> impl Parser<&'a [u8], Output = Self, Error = ParseError<&'a [u8]>> + Clone {
    move |input| {
      let (rest, input) = take(data_size).parse(input)?;
      let (remaining_data, str) = string(input)?;

      Ok((
        rest,
        Self {
          content: str.to_string(),
          remaining_data: remaining_data.into(),
        },
      ))
    }
  }
}

impl ModelMarshal for CustomDataStringContent {
  type Header = CustomDataHeader;
  const HEADER_SIZE: usize = 16usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    let _ = self.content.marshal(&mut w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    let header = CustomDataHeader {
      data_size: data_size as u64,
      data_type: CustomDataType::String,
    };

    Ok(header)
  }
}

/// Content data of unknown CustomData.
#[derive(Debug, Clone)]
pub struct CustomDataUnknownContent {
  data_type_value: u8,
  remaining_data: Vec<u8>,
}

impl<'a> CustomDataUnknownContent {
  fn parser(
    data_size: usize,
    data_type_value: u8,
  ) -> impl Parser<&'a [u8], Output = Self, Error = ParseError<&'a [u8]>> + Clone {
    move |input: &'a [u8]| {
      let (rest, input) = take(data_size).parse(input)?;

      Ok((
        rest,
        Self {
          data_type_value,
          remaining_data: input.into(),
        },
      ))
    }
  }
}

impl ModelMarshal for CustomDataUnknownContent {
  type Header = CustomDataHeader;
  const HEADER_SIZE: usize = 16usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    let header = CustomDataHeader {
      data_size: data_size as u64,
      data_type: CustomDataType::Unknown(self.data_type_value),
    };

    Ok(header)
  }
}

/// Store some custom data set by the users.
/// <https://docs.pixquare.art/pixquare-file/binary-specs#content>
#[derive(Debug, Clone)]
pub enum CustomData {
  String(CustomDataStringContent),
  Unknown(CustomDataUnknownContent),
}

impl CustomData {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (input, header) = CustomDataHeader::parse(input)?;

    match header.data_type {
      CustomDataType::String => {
        let (input, content) =
          CustomDataStringContent::parser(header.data_size as usize).parse(input)?;

        Ok((input, Self::String(content)))
      }
      CustomDataType::Unknown(v) => {
        let (input, content) =
          CustomDataUnknownContent::parser(header.data_size as usize, v).parse(input)?;

        Ok((input, Self::Unknown(content)))
      }
    }
  }
}

impl Marshal for CustomData {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    match self {
      CustomData::String(content) => {
        content.marshal(w)?;
      }
      CustomData::Unknown(content) => {
        content.marshal(w)?;
      }
    }

    Ok(())
  }
}

/// Header data of FrameContent.
/// 32 bytes
/// <https://docs.pixquare.art/pixquare-file/binary-specs#header-32-bytes>
#[derive(Debug)]
struct FrameContentHeader {
  /// Size of this model.
  data_size: u64,
  /// ID length.
  id_len: u8,
  /// Uncompressed color data length.
  /// width x height x pixel length (4 for RGBA and 1 for indexed).
  color_len: u32,
  /// Color data length.
  compressed_color_len: u32,
  /// Backward compatibility. Always `0b00000001` .
  _compat: OptionSet<u8>,
}

impl FrameContentHeader {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, input) = take(32usize).parse(input)?;

    let (_input, (data_size, id_len, color_len, compressed_color_len, _compat)) =
      (le_u64, le_u8, le_u32, le_u32, option_set_u8).parse(input)?;

    Ok((
      rest,
      Self {
        data_size,
        id_len,
        color_len,
        compressed_color_len,
        _compat,
      },
    ))
  }
}

impl Marshal for FrameContentHeader {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    self.data_size.marshal(w)?;
    self.id_len.marshal(w)?;
    self.color_len.marshal(w)?;
    self.compressed_color_len.marshal(w)?;
    self._compat.marshal(w)?;

    Ok(())
  }
}

/// The color data of a cel.
/// <https://docs.pixquare.art/pixquare-file/binary-specs#content-1>
#[derive(Debug, Clone)]
pub struct FrameContent {
  pub id: String,
  pub color_bytes: Vec<u8>,
  remaining_data: Vec<u8>,
  pub(crate) _image: Option<Vec<ArgbColor>>,
}

impl FrameContent {
  /// Refresh _image data from current color_bytes.
  pub(crate) fn refresh_image(
    &mut self,
    color_depth: ColorDepth,
    palette: &[ArgbColor],
  ) -> Result<(), ArtworkOperationError> {
    match color_depth {
      ColorDepth::Rgb => {
        let (_remaining_decompressed, image) = many0(argb_color)
          .parse(&self.color_bytes)
          .map_err(|_e| ArtworkOperationError::InvalidColorData)?;

        self._image = Some(image);
      }
      ColorDepth::Indexed => {
        let image: Result<Vec<ArgbColor>, ArtworkOperationError> = self
          .color_bytes
          .iter()
          .copied()
          .map(|index| {
            if index == u8::MAX {
              Ok(ArgbColor::TRANSPARENT)
            } else {
              palette
                .get(index as usize)
                .copied()
                .ok_or(ArtworkOperationError::InvalidColorData)
            }
          })
          .collect();

        let image = image?;

        self._image = Some(image);
      }
      ColorDepth::Unknown(_) => {
        self._image = None;
      }
    }

    Ok(())
  }

  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (input, header) = FrameContentHeader::parse(input)?;
    let (rest, input) = take(header.data_size as usize).parse(input)?;

    let (input, id) = dumb_string(header.id_len as usize).parse(input)?;
    let (remaining_data, color_bytes) =
      compressed_color_bytes(header.compressed_color_len as usize).parse(input)?;

    Ok((
      rest,
      Self {
        id: id.to_string(),
        color_bytes,
        remaining_data: remaining_data.into(),
        _image: None,
      },
    ))
  }
}

impl ModelMarshal for FrameContent {
  type Header = FrameContentHeader;
  const HEADER_SIZE: usize = 32usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    let id_len = self.id.len();
    let color_len = self.color_bytes.len();

    let mut color_buf = Vec::new();
    for color in self.color_bytes.iter() {
      color.marshal(&mut color_buf)?;
    }
    // encode colors
    let reader = BufReader::new(&color_buf[..]);
    let mut encoder = DeflateEncoder::new(reader, Compression::best());

    // Swift's standard zlib library uses the “Header + Deflate” encoding format,
    // which does not include an Adler-32 checksum.
    // Therefore, I manually add zlib's default header to the Deflate-encoded data.
    let mut compressed_color_data = ZLIB_DEFAULT_HEADER.to_vec();
    let _ = encoder.read_to_end(&mut compressed_color_data)?;
    let compressed_color_len = compressed_color_data.len();

    DumbString::new(self.id.clone()).marshal(&mut w)?;
    TypeN::new(&compressed_color_data).marshal(&mut w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(FrameContentHeader {
      data_size: data_size as u64,
      id_len: id_len as u8,
      color_len: color_len as u32,
      compressed_color_len: compressed_color_len as u32,
      _compat: OptionSet::<u8>::new(0b00000001),
    })
  }
}

/// Header data of TilemapFrameContent.
/// 32 bytes
/// <https://docs.pixquare.art/pixquare-file/binary-specs#header-32-bytes-1>
#[derive(Debug)]
struct TilemapFrameContentHeader {
  /// Size of this model.
  data_size: u64,
}

impl TilemapFrameContentHeader {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, input) = take(32usize).parse(input)?;

    let (_input, data_size) = le_u64.parse(input)?;

    Ok((rest, Self { data_size }))
  }
}

impl Marshal for TilemapFrameContentHeader {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    self.data_size.marshal(w)?;

    Ok(())
  }
}

/// The alignment of a tilemap cel.
/// <https://docs.pixquare.art/pixquare-file/binary-specs#content-2>
#[derive(Debug, Clone)]
pub struct TilemapFrameContent {
  pub id: String,
  pub tile_size: Size,
  /// Alignment of tile on the canvas.
  /// UInt16.max is for unassigned tiles.
  pub tiles: Vec<u16>,
  remaining_data: Vec<u8>,
}

impl TilemapFrameContent {
  /// Returns value of unassigned tile.
  /// UInt16.max is for unassigned tiles.
  /// <https://docs.pixquare.art/pixquare-file/binary-specs?q=user+data#content-2>
  pub fn unassigned_tile() -> u16 {
    u16::MAX
  }

  /// Returns whether the tile is unassigned.
  pub fn is_unassigned_tile(tile_index: u16) -> bool {
    tile_index == Self::unassigned_tile()
  }

  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (input, header) = TilemapFrameContentHeader::parse(input)?;
    let (rest, input) = take(header.data_size as usize).parse(input)?;

    let (input, (id, tile_size, tiles_len)) = (string, size, le_u64).parse(input)?;
    // this prefix is a byte length, not array length.
    // `2` is byte size of each element.
    let (remaining_data, tiles) = type_n(le_u16, (tiles_len / 2) as usize).parse(input)?;

    Ok((
      rest,
      Self {
        id: id.to_string(),
        tile_size,
        tiles,
        remaining_data: remaining_data.into(),
      },
    ))
  }
}

impl ModelMarshal for TilemapFrameContent {
  type Header = TilemapFrameContentHeader;
  const HEADER_SIZE: usize = 32usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    let _ = self.id.marshal(&mut w)?;
    self.tile_size.marshal(&mut w)?;

    let mut tiles_buf = Vec::<u8>::new();
    TypeN::new(&self.tiles).marshal(&mut tiles_buf)?;
    let tiles_len = tiles_buf.len() as u64;
    tiles_len.marshal(&mut w)?;
    TypeN::new(&tiles_buf).marshal(&mut w)?;

    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(TilemapFrameContentHeader {
      data_size: data_size as u64,
    })
  }
}

/// Header data of Frame.
/// 32 bytes
/// <https://docs.pixquare.art/pixquare-file/binary-specs#header-32-bytes-2>
#[derive(Debug)]
struct FrameHeader {
  /// Size of this model.
  data_size: u32,
  /// ID length.
  id_len: u8,
  /// Content ID length.
  content_len: u8,
}

impl FrameHeader {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, input) = take(32usize).parse(input)?;

    let (_input, (data_size, id_len, content_len)) = (le_u32, le_u8, le_u8).parse(input)?;

    Ok((
      rest,
      Self {
        data_size,
        id_len,
        content_len,
      },
    ))
  }
}

impl Marshal for FrameHeader {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    self.data_size.marshal(w)?;
    self.id_len.marshal(w)?;
    self.content_len.marshal(w)?;

    Ok(())
  }
}

/// A frame of the artwork.
/// <https://docs.pixquare.art/pixquare-file/binary-specs#content-3>
#[derive(Debug, Clone)]
pub struct Frame {
  /// ID.
  /// The length is specified in the header.
  /// Frames with the same index have the same ID.
  pub id: String,
  /// Duration.
  /// Frames with the same index have the same duration.
  pub duration: u32,
  pub selected: bool,
  /// Content ID
  /// The length is specified in the header.
  /// This is the ID of the `FrameContent` for `Layer` and `TilemapFrameContent` for `TilemapLayer`.
  pub content_id: String,
  /// Value from 0 to 1 is the actual value.
  /// 2 means using the opacity of the Layer.
  /// Default: 2
  pub opacity: f16,
  /// Default: 0.
  pub z_index: i16,
  /// Custom datas set by the users.
  pub custom_datas: Vec<CustomData>,
  remaining_data: Vec<u8>,
}

impl Frame {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (input, header) = FrameHeader::parse(input)?;
    let (rest, input) = take(header.data_size as usize).parse(input)?;

    let (remaining_data, (id, duration, selected, content_id, opacity, z_index, custom_datas)) = (
      dumb_string(header.id_len as usize),
      le_u32,
      bool,
      dumb_string(header.content_len as usize),
      float16,
      le_i16,
      array_type(CustomData::parse),
    )
      .parse(input)?;

    Ok((
      rest,
      Self {
        id: id.to_string(),
        duration,
        selected,
        content_id: content_id.to_string(),
        opacity,
        z_index,
        custom_datas,
        remaining_data: remaining_data.into(),
      },
    ))
  }
}

impl ModelMarshal for Frame {
  type Header = FrameHeader;
  const HEADER_SIZE: usize = 32usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    let id_len = self.id.len();
    let content_len = self.content_id.len();

    DumbString::new(self.id.clone()).marshal(&mut w)?;
    self.duration.marshal(&mut w)?;
    self.selected.marshal(&mut w)?;
    DumbString::new(self.content_id.clone()).marshal(&mut w)?;
    self.opacity.marshal(&mut w)?;
    self.z_index.marshal(&mut w)?;
    self.custom_datas.marshal(&mut w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(FrameHeader {
      data_size: data_size as u32,
      id_len: id_len as u8,
      content_len: content_len as u8,
    })
  }
}

/// Header data of SymmetryLine.
/// 16 bytes.
/// <https://docs.pixquare.art/pixquare-file/binary-specs#header-16-bytes-1>
#[derive(Debug)]
struct SymmetryLineHeader {
  /// Size of this model.
  data_size: u32,
  /// ID length.
  id_len: u8,
  /// Backward compatibility. Always `0b00000011` .
  _compat: OptionSet<u8>,
}

impl SymmetryLineHeader {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, input) = take(16usize).parse(input)?;

    let (_input, (data_size, id_len, _compat)) = (le_u32, le_u8, option_set_u8).parse(input)?;

    Ok((
      rest,
      Self {
        data_size,
        id_len,
        _compat,
      },
    ))
  }
}

impl Marshal for SymmetryLineHeader {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    self.data_size.marshal(w)?;
    self.id_len.marshal(w)?;
    self._compat.marshal(w)?;

    Ok(())
  }
}

/// Settings of symmetry line.
/// <https://docs.pixquare.art/pixquare-file/binary-specs#content-4>
#[derive(Debug, Clone)]
pub struct SymmetryLine {
  /// ID.
  /// The length is specified in the header.
  pub id: String,
  pub color: ArgbColor,
  pub selected: bool,
  pub enabled: bool,
  /// x-value of the origin.
  pub origin_x: f32,
  /// y-value of the origin.
  pub origin_y: f32,
  /// Rotation angle in radians.
  pub angle: f32,
  pub segment_count: u8,
  pub symmetry_type: SymmetryType,
  remaining_data: Vec<u8>,
}

impl SymmetryLine {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (input, header) = SymmetryLineHeader::parse(input)?;
    let (rest, input) = take(header.data_size as usize).parse(input)?;

    let (
      remaining_data,
      (id, color, selected, enabled, origin_x, origin_y, angle, segment_count, symmetry_type),
    ) = (
      dumb_string(header.id_len as usize),
      argb_color,
      bool,
      bool,
      le_f32,
      le_f32,
      le_f32,
      le_u8,
      map(le_u8, |b| b.into()),
    )
      .parse(input)?;

    Ok((
      rest,
      Self {
        id: id.to_string(),
        color,
        selected,
        enabled,
        origin_x,
        origin_y,
        angle,
        segment_count,
        symmetry_type,
        remaining_data: remaining_data.into(),
      },
    ))
  }
}

impl ModelMarshal for SymmetryLine {
  type Header = SymmetryLineHeader;
  const HEADER_SIZE: usize = 16usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    let id_len = self.id.len();

    DumbString::new(self.id.clone()).marshal(&mut w)?;
    self.color.marshal(&mut w)?;
    self.selected.marshal(&mut w)?;
    self.enabled.marshal(&mut w)?;
    self.origin_x.marshal(&mut w)?;
    self.origin_y.marshal(&mut w)?;
    self.angle.marshal(&mut w)?;
    self.segment_count.marshal(&mut w)?;
    self.symmetry_type.marshal(&mut w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(SymmetryLineHeader {
      data_size: data_size as u32,
      id_len: id_len as u8,
      _compat: OptionSet::<u8>::new(0b00000011),
    })
  }
}

/// Header data of Tag.
/// 16 bytes.
/// <https://docs.pixquare.art/pixquare-file/binary-specs#header-16-bytes-2>
#[derive(Debug)]
struct TagHeader {
  /// Size of this model.
  data_size: u32,
  /// ID length.
  id_len: u8,
  /// Name length.
  name_len: u8,
}

impl TagHeader {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, input) = take(16usize).parse(input)?;

    let (_input, (data_size, id_len, name_len)) = (le_u32, le_u8, le_u8).parse(input)?;

    Ok((
      rest,
      Self {
        data_size,
        id_len,
        name_len,
      },
    ))
  }
}

impl Marshal for TagHeader {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    self.data_size.marshal(w)?;
    self.id_len.marshal(w)?;
    self.name_len.marshal(w)?;

    Ok(())
  }
}

/// Tag is a collection data of consecutive frames.
/// <https://docs.pixquare.art/pixquare-file/binary-specs#content-5>
#[derive(Debug, Clone)]
pub struct Tag {
  /// ID.
  /// The length is specified in the header.
  pub id: String,
  /// Name.
  /// The length is specified in the header.
  pub name: String,
  /// Start frame index.
  pub start_index: u16,
  /// End frame index.
  pub end_index: u16,
  pub selected: bool,
  pub color: ArgbColor,
  pub direction: AnimationDirection,
  pub loop_count: u16,
  /// This property is not listed in the official binary-spec.
  pub enabled: bool,
  remaining_data: Vec<u8>,
}

impl Tag {
  /// Returns whether the loop setting for this tag is infinite loop.
  pub fn is_infinite_loop(&self) -> bool {
    self.loop_count == 0
  }

  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (input, header) = TagHeader::parse(input)?;
    let (rest, input) = take(header.data_size as usize).parse(input)?;

    let (
      remaining_data,
      (id, name, start_index, end_index, selected, color, direction, loop_count, enabled),
    ) = (
      dumb_string(header.id_len as usize),
      dumb_string(header.name_len as usize),
      le_u16,
      le_u16,
      bool,
      argb_color,
      map(le_u8, |b| b.into()),
      le_u16,
      bool,
    )
      .parse(input)?;

    Ok((
      rest,
      Self {
        id: id.to_string(),
        name: name.to_string(),
        start_index,
        end_index,
        selected,
        color,
        direction,
        loop_count,
        enabled,
        remaining_data: remaining_data.into(),
      },
    ))
  }
}

impl ModelMarshal for Tag {
  type Header = TagHeader;
  const HEADER_SIZE: usize = 16usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    let id_len = self.id.len();
    let name_len = self.name.len();

    DumbString::new(self.id.clone()).marshal(&mut w)?;
    DumbString::new(self.name.clone()).marshal(&mut w)?;
    self.start_index.marshal(&mut w)?;
    self.end_index.marshal(&mut w)?;
    self.selected.marshal(&mut w)?;
    self.color.marshal(&mut w)?;
    self.direction.marshal(&mut w)?;
    self.loop_count.marshal(&mut w)?;
    self.enabled.marshal(&mut w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(TagHeader {
      data_size: data_size as u32,
      id_len: id_len as u8,
      name_len: name_len as u8,
    })
  }
}

/// Header data of PaletteOrganization for Tileset.
/// 32 bytes
#[derive(Debug)]
struct TilesetPaletteOrganizationHeader {
  /// Size of this model.
  data_size: u32,
  /// This size is probably 8 bytes.
  /// Referring to PaletteOrganization.
  organization_type: PaletteOrganizationType,
}

impl TilesetPaletteOrganizationHeader {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, input) = take(32usize).parse(input)?;

    let (_input, (data_size, organization_type)) =
      (le_u32, map(le_u8, |b| b.into())).parse(input)?;

    Ok((
      rest,
      Self {
        data_size,
        organization_type,
      },
    ))
  }
}

impl Marshal for TilesetPaletteOrganizationHeader {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    self.data_size.marshal(w)?;
    self.organization_type.marshal(w)?;

    Ok(())
  }
}

/// Content data of Packed for TilesetPaletteOrganization.
#[derive(Debug, Clone, PartialEq)]
struct TilesetPaletteOrganizationPackedContent;

impl ModelMarshal for TilesetPaletteOrganizationPackedContent {
  type Header = TilesetPaletteOrganizationHeader;
  const HEADER_SIZE: usize = 32usize;

  fn write_data<W: CountingWrite>(&self, w: &mut W) -> PMResult<Self::Header> {
    let data_size = w.written_bytes();
    Ok(TilesetPaletteOrganizationHeader {
      data_size: data_size as u32,
      organization_type: PaletteOrganizationType::Packed,
    })
  }
}

/// Content data of Anywhere for TilesetPaletteOrganization.
#[derive(Debug, Clone, PartialEq)]
pub struct TilesetPaletteOrganizationAnywhereContent {
  arrangements: Vec<bool>,
  remaining_data: Vec<u8>,
}

impl<'a> TilesetPaletteOrganizationAnywhereContent {
  fn parser(
    data_size: usize,
  ) -> impl Parser<&'a [u8], Output = Self, Error = ParseError<&'a [u8]>> + Clone {
    move |input| {
      let (rest, input) = take(data_size).parse(input)?;
      let (remaining_data, arrangements) = array_type(bool).parse(input)?;

      Ok((
        rest,
        Self {
          arrangements,
          remaining_data: remaining_data.into(),
        },
      ))
    }
  }
}

impl ModelMarshal for TilesetPaletteOrganizationAnywhereContent {
  type Header = TilesetPaletteOrganizationHeader;
  const HEADER_SIZE: usize = 32usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    self.arrangements.marshal(&mut w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(TilesetPaletteOrganizationHeader {
      data_size: data_size as u32,
      organization_type: PaletteOrganizationType::Anywhere,
    })
  }
}

/// Content data of unknown TilesetPaletteOrganization.
#[derive(Debug, Clone, PartialEq)]
pub struct TilesetPaletteOrganizationUnknownContent {
  data_type_value: u8,
  remaining_data: Vec<u8>,
}

impl<'a> TilesetPaletteOrganizationUnknownContent {
  fn parser(
    data_size: usize,
    data_type_value: u8,
  ) -> impl Parser<&'a [u8], Output = Self, Error = ParseError<&'a [u8]>> + Clone {
    move |input: &'a [u8]| {
      let (rest, remaining_data) = take(data_size).parse(input)?;

      Ok((
        rest,
        Self {
          data_type_value,
          remaining_data: remaining_data.into(),
        },
      ))
    }
  }
}

impl ModelMarshal for TilesetPaletteOrganizationUnknownContent {
  type Header = TilesetPaletteOrganizationHeader;
  const HEADER_SIZE: usize = 32usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(Self::Header {
      data_size: data_size as u32,
      organization_type: PaletteOrganizationType::Unknown(self.data_type_value),
    })
  }
}

/// PaletteOrganization settings for Tileset.
/// This model is not listed in the official binary-spec.
/// (This is the data structure I analyzed from real binary data :))
#[derive(Debug, Clone, PartialEq)]
pub enum TilesetPaletteOrganization {
  Packed,
  Anywhere(TilesetPaletteOrganizationAnywhereContent),
  Unknown(TilesetPaletteOrganizationUnknownContent),
}

impl TilesetPaletteOrganization {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (input, header) = TilesetPaletteOrganizationHeader::parse(input)?;

    match header.organization_type {
      PaletteOrganizationType::Packed => Ok((input, Self::Packed)),
      PaletteOrganizationType::Anywhere => {
        let (input, content) =
          TilesetPaletteOrganizationAnywhereContent::parser(header.data_size as usize)
            .parse(input)?;

        Ok((input, Self::Anywhere(content)))
      }
      PaletteOrganizationType::Unknown(v) => {
        let (input, content) =
          TilesetPaletteOrganizationUnknownContent::parser(header.data_size as usize, v)
            .parse(input)?;

        Ok((input, Self::Unknown(content)))
      }
    }
  }
}

impl Marshal for TilesetPaletteOrganization {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    match self {
      TilesetPaletteOrganization::Packed => {
        TilesetPaletteOrganizationPackedContent.marshal(w)?;

        Ok(())
      }
      TilesetPaletteOrganization::Anywhere(content) => {
        content.marshal(w)?;

        Ok(())
      }
      TilesetPaletteOrganization::Unknown(content) => {
        content.marshal(w)?;

        Ok(())
      }
    }
  }
}

/// Header data of Tileset.
/// 32 bytes
/// <https://docs.pixquare.art/pixquare-file/binary-specs#header-32-bytes-3>
#[derive(Debug)]
struct TilesetHeader {
  /// Size of this model.
  data_size: u32,
}

impl TilesetHeader {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, input) = take(32usize).parse(input)?;

    let (_input, data_size) = le_u32.parse(input)?;

    Ok((rest, Self { data_size }))
  }
}

impl Marshal for TilesetHeader {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    self.data_size.marshal(w)?;

    Ok(())
  }
}

/// 32 bytes
/// <https://docs.pixquare.art/pixquare-file/binary-specs#content-6>
#[derive(Debug, Clone)]
pub struct Tileset {
  pub id: String,
  pub name: String,
  pub tile_size: Size,
  /// Compressed color data of each tile using zlib compression.
  /// After decompressing, it will be in the form of `[ARGBColor]`.
  pub tile_image_bytes: Vec<Vec<u8>>,
  /// Tiles per row.
  /// Default: 6
  pub tiles_per_row: u16,
  /// Default: Black
  pub grid_color: ArgbColor,
  /// The palette organization for this tileset.
  pub palette_organization: TilesetPaletteOrganization,
  remaining_data: Vec<u8>,
  pub(crate) _tile_images: Option<Vec<Vec<ArgbColor>>>,
}

impl Tileset {
  /// Refresh _tile_images data from current tile_image_bytes.
  pub(crate) fn refresh_tile_images(
    &mut self,
    color_depth: ColorDepth,
    palette: &[ArgbColor],
  ) -> Result<(), ArtworkOperationError> {
    match color_depth {
      ColorDepth::Rgb => {
        let tile_images: Result<Vec<Vec<ArgbColor>>, ArtworkOperationError> = self
          .tile_image_bytes
          .iter()
          .map(|image_bytes| {
            let (_remaining_decompressed, colors) = many0(argb_color)
              .parse(image_bytes)
              .map_err(|_e| ArtworkOperationError::InvalidColorData)?;

            Ok(colors)
          })
          .collect();

        let tile_images = tile_images?;

        self._tile_images = Some(tile_images);
      }
      ColorDepth::Indexed => {
        let tile_images: Result<Vec<Vec<ArgbColor>>, ArtworkOperationError> = self
          .tile_image_bytes
          .iter()
          .map(|image_byte| {
            image_byte
              .iter()
              .copied()
              .map(|index| {
                if index == u8::MAX {
                  Ok(ArgbColor::TRANSPARENT)
                } else {
                  palette
                    .get(index as usize)
                    .copied()
                    .ok_or(ArtworkOperationError::InvalidColorData)
                }
              })
              .collect()
          })
          .collect();

        let tile_images = tile_images?;

        self._tile_images = Some(tile_images);
      }
      ColorDepth::Unknown(_) => {
        self._tile_images = None;
      }
    }

    Ok(())
  }

  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (input, header) = TilesetHeader::parse(input)?;
    let (rest, input) = take(header.data_size as usize).parse(input)?;

    let (
      remaining_data,
      (id, name, tile_size, tile_image_bytes, tiles_per_row, grid_color, palette_organization),
    ) = (
      string,
      string,
      size,
      array_type(Tileset::compressed_colors),
      le_u16,
      argb_color,
      TilesetPaletteOrganization::parse,
    )
      .parse(input)?;

    Ok((
      rest,
      Self {
        id: id.to_string(),
        name: name.to_string(),
        tile_size,
        tile_image_bytes,
        tiles_per_row,
        grid_color,
        palette_organization,
        remaining_data: remaining_data.into(),
        _tile_images: None,
      },
    ))
  }

  /// Combinator of compressed argb colors for tile images.
  /// The Tileset documentation labels this as `[ARGBColor]`,
  /// but each compressed tile contains the raw, consecutive ARGBColor values.
  /// Unlike other `[Type]` values in the format, there is no leading UInt64 count.
  fn compressed_colors(input: &[u8]) -> PPResult<&[u8], Vec<u8>> {
    let (input, compressed_data) = array_type(le_u8).parse(input)?;
    let deflate_data = compressed_data
      .get(2..)
      .ok_or(nom::Err::Failure(ParseError::InvalidZlibData))?;

    let mut decoder = DeflateDecoder::new(deflate_data);
    let mut decompressed_bytes = Vec::new();
    let _ = decoder
      .read_to_end(&mut decompressed_bytes)
      .map_err(|_e| nom::Err::Error(ParseError::InvalidZlibData))?;

    Ok((input, decompressed_bytes))
  }
}

impl ModelMarshal for Tileset {
  type Header = TilesetHeader;
  const HEADER_SIZE: usize = 32usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    let _ = self.id.marshal(&mut w)?;
    let _ = self.name.marshal(&mut w)?;
    self.tile_size.marshal(&mut w)?;

    let mut compressed_colors = Vec::<Vec<u8>>::new();
    for image_colors in self.tile_image_bytes.iter() {
      let mut color_data = Vec::<u8>::new();
      TypeN::new(image_colors).marshal(&mut color_data)?;

      let mut encoder = DeflateEncoder::new(&color_data[..], Compression::best());
      // Swift's standard zlib library uses the “Header + Deflate” encoding format,
      // which does not include an Adler-32 checksum.
      // Therefore, I manually add zlib's default header to the Deflate-encoded data.
      let mut compressed_color_data = ZLIB_DEFAULT_HEADER.to_vec();
      let _ = encoder.read_to_end(&mut compressed_color_data)?;
      compressed_colors.push(compressed_color_data);
    }

    compressed_colors.marshal(&mut w)?;
    self.tiles_per_row.marshal(&mut w)?;
    self.grid_color.marshal(&mut w)?;
    self.palette_organization.marshal(&mut w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(TilesetHeader {
      data_size: data_size as u32,
    })
  }
}

/// Header data of Fx.
/// 16 bytes
/// <https://docs.pixquare.art/pixquare-file/binary-specs#header-16-bytes-3>
#[derive(Debug)]
struct FxHeader {
  /// Total size of this model.
  data_size: u64,
  /// Fx type.
  fx_type: FxType,
}

impl FxHeader {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, input) = take(16usize).parse(input)?;

    let (_input, (data_size, fx_type)) = (le_u64, le_u8.map(|b| b.into())).parse(input)?;

    Ok((rest, Self { data_size, fx_type }))
  }
}

impl Marshal for FxHeader {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    self.data_size.marshal(w)?;
    self.fx_type.marshal(w)?;

    Ok(())
  }
}

/// Content data of color overlay for Fx.
#[derive(Debug, Clone)]
pub struct FxColorOverlayContent {
  pub enabled: bool,
  pub color: ArgbColor,
  pub blend_mode: BlendMode,
  remaining_data: Vec<u8>,
}

impl<'a> FxColorOverlayContent {
  fn parser(
    data_size: usize,
  ) -> impl Parser<&'a [u8], Output = Self, Error = ParseError<&'a [u8]>> + Clone {
    move |input| {
      let (rest, input) = take(data_size).parse(input)?;

      let (remaining_data, (enabled, color, blend_mode)) =
        (bool, argb_color, blend_mode).parse(input)?;

      Ok((
        rest,
        Self {
          enabled,
          color,
          blend_mode,
          remaining_data: remaining_data.into(),
        },
      ))
    }
  }

  fn apply(&self, source: &[ArgbColor]) -> Result<Vec<ArgbColor>, ArtworkOperationError> {
    if !self.enabled {
      return Ok(source.into());
    }

    let mut overlay = vec![self.color; source.len()];

    for (index, s) in source.iter().enumerate() {
      overlay[index].multiply_alpha(s.a);
    }

    let mut offscreen: Vec<ArgbColor> = source.into();
    batch_blend_with_in_place(
      &overlay,
      &mut offscreen,
      self.blend_mode.into(),
      PorterDuff::SourceOver,
    )?;

    Ok(offscreen)
  }
}

impl ModelMarshal for FxColorOverlayContent {
  type Header = FxHeader;
  const HEADER_SIZE: usize = 16usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    self.enabled.marshal(&mut w)?;
    self.color.marshal(&mut w)?;
    self.blend_mode.marshal(&mut w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(FxHeader {
      data_size: data_size as u64,
      fx_type: FxType::ColorOverlay,
    })
  }
}

/// Content data of outline for Fx.
#[derive(Debug, Clone)]
pub struct FxOutlineContent {
  pub enabled: bool,
  pub corners: Corners,
  pub color: ArgbColor,
  pub ignored_colors: Vec<ArgbColor>,
  /// Outside/inside
  /// true - outside
  /// false - inside
  pub is_outside: bool,
  pub is_water_color_on: bool,
  remaining_data: Vec<u8>,
}

impl<'a> FxOutlineContent {
  pub(crate) fn apply(
    &self,
    source: &[ArgbColor],
    canvas_size: &Size,
  ) -> Result<Vec<ArgbColor>, ArtworkOperationError> {
    if !self.enabled {
      return Ok(source.into());
    }
    let mut overlay: Vec<ArgbColor> =
      vec![ArgbColor::TRANSPARENT; canvas_size.width as usize * canvas_size.height as usize];

    if self.is_outside {
      outside_gradient(
        source,
        &mut overlay,
        canvas_size,
        &self.corners,
        &self.color,
        &self.ignored_colors,
      );
    } else {
      inside_gradient(
        source,
        &mut overlay,
        canvas_size,
        &self.corners,
        &self.color,
        &self.ignored_colors,
      );
    }

    let mut offscreen: Vec<ArgbColor> = source.into();

    if self.is_water_color_on {
      batch_blend_with_in_place(
        &overlay,
        &mut offscreen,
        BlendMode::Normal.into(),
        PorterDuff::SourceOver,
      )?;
    } else {
      for (index, pixel) in overlay.iter().enumerate() {
        if pixel.a != 0 {
          offscreen[index] = *pixel;
        }
      }
    }

    Ok(offscreen)
  }

  fn parser(
    data_size: usize,
  ) -> impl Parser<&'a [u8], Output = Self, Error = ParseError<&'a [u8]>> + Clone {
    move |input| {
      let (rest, input) = take(data_size).parse(input)?;

      let (remainig_data, (enabled, corners, color, ignored_colors, is_outside, is_water_color_on)) =
        (
          bool,
          corners,
          argb_color,
          array_type(argb_color),
          bool,
          bool,
        )
          .parse(input)?;

      Ok((
        rest,
        Self {
          enabled,
          corners,
          color,
          ignored_colors,
          is_outside,
          is_water_color_on,
          remaining_data: remainig_data.into(),
        },
      ))
    }
  }
}

impl ModelMarshal for FxOutlineContent {
  type Header = FxHeader;
  const HEADER_SIZE: usize = 16usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    self.enabled.marshal(&mut w)?;
    self.corners.marshal(&mut w)?;
    self.color.marshal(&mut w)?;
    self.ignored_colors.marshal(&mut w)?;
    self.is_outside.marshal(&mut w)?;
    self.is_water_color_on.marshal(&mut w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(FxHeader {
      data_size: data_size as u64,
      fx_type: FxType::Outline,
    })
  }
}

/// Content data of anti-aliasing for Fx.
#[derive(Debug, Clone)]
pub struct FxAntiAliasingContent {
  pub enabled: bool,
  /// Set of corners.
  pub corners: Vec<Corners>,
  pub intensity: f32,
  remaining_data: Vec<u8>,
}

impl<'a> FxAntiAliasingContent {
  pub(crate) fn apply(
    &self,
    source: &[ArgbColor],
    canvas_size: &Size,
  ) -> Result<Vec<ArgbColor>, ArtworkOperationError> {
    if !self.enabled {
      return Ok(source.into());
    }
    let mut aliasing: Vec<ArgbColor> =
      vec![ArgbColor::TRANSPARENT; canvas_size.width as usize * canvas_size.height as usize];

    hit_or_miss(
      source,
      &mut aliasing,
      canvas_size,
      &self.corners,
      self.intensity,
    );

    let mut offscreen: Vec<ArgbColor> = source.into();

    batch_blend_with_in_place(
      &aliasing,
      &mut offscreen,
      BlendMode::Normal.into(),
      PorterDuff::SourceOver,
    )?;

    Ok(offscreen)
  }

  fn parser(
    data_size: usize,
  ) -> impl Parser<&'a [u8], Output = Self, Error = ParseError<&'a [u8]>> + Clone {
    move |input| {
      let (rest, input) = take(data_size).parse(input)?;
      let (remaining_data, (enabled, corners, intensity)) =
        (bool, array_type(corners), le_f32).parse(input)?;

      Ok((
        rest,
        Self {
          enabled,
          corners,
          intensity,
          remaining_data: remaining_data.into(),
        },
      ))
    }
  }
}

impl ModelMarshal for FxAntiAliasingContent {
  type Header = FxHeader;
  const HEADER_SIZE: usize = 16usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    self.enabled.marshal(&mut w)?;
    self.corners.marshal(&mut w)?;
    self.intensity.marshal(&mut w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(FxHeader {
      data_size: data_size as u64,
      fx_type: FxType::AntiAliasing,
    })
  }
}

/// Content data of pattern overlay for Fx.
#[derive(Debug, Clone)]
pub struct FxPatternOverlayContent {
  pub enabled: bool,
  pub patterns: Vec<ArgbColor>,
  pub pattern_size: Size,
  pub opacity: f32,
  pub blend_mode: BlendMode,
  remaining_data: Vec<u8>,
}

impl<'a> FxPatternOverlayContent {
  pub(crate) fn apply(
    &self,
    source: &[ArgbColor],
    canvas_size: &Size,
  ) -> Result<Vec<ArgbColor>, ArtworkOperationError> {
    if !self.enabled {
      return Ok(source.into());
    }
    let mut overlay: Vec<ArgbColor> =
      vec![ArgbColor::TRANSPARENT; canvas_size.width as usize * canvas_size.height as usize];

    let repeat_count_x = (canvas_size.width).div_ceil(self.pattern_size.width) as usize;
    let repeat_count_y = (canvas_size.height).div_ceil(self.pattern_size.height) as usize;

    for repeat_y in 0..repeat_count_y {
      let grid_y = repeat_y * self.pattern_size.height as usize;

      for repeat_x in 0..repeat_count_x {
        let grid_x = repeat_x * self.pattern_size.width as usize;

        for (pixel_index, pattern_pixel) in self.patterns.iter().enumerate() {
          let pattern_x = pixel_index % self.pattern_size.width as usize;
          let pattern_y = pixel_index / self.pattern_size.width as usize;

          if (grid_x + pattern_x >= canvas_size.width as usize)
            || (grid_y + pattern_y >= canvas_size.height as usize)
          {
            continue;
          }
          let canvas_index = (grid_y + pattern_y) * canvas_size.width as usize + grid_x + pattern_x;

          overlay[canvas_index] = *pattern_pixel;
        }
      }
    }

    for (index, s) in source.iter().enumerate() {
      overlay[index].multiply_alpha_f32(self.opacity);
      overlay[index].multiply_alpha(s.a);
    }

    let mut offscreen: Vec<ArgbColor> = source.into();
    batch_blend_with_in_place(
      &overlay,
      &mut offscreen,
      self.blend_mode.into(),
      PorterDuff::SourceOver,
    )?;

    Ok(offscreen)
  }

  fn parser(
    data_size: usize,
  ) -> impl Parser<&'a [u8], Output = Self, Error = ParseError<&'a [u8]>> + Clone {
    move |input| {
      let (rest, input) = take(data_size).parse(input)?;
      let (remaining_data, (enabled, patterns, pattern_size, opacity, blend_mode)) = (
        bool,
        array_type(le_u8).map_res(|data| data.chunks(4).map(|chunk| chunk.try_into()).collect()),
        size,
        le_f32,
        blend_mode,
      )
        .parse(input)?;

      Ok((
        rest,
        Self {
          enabled,
          patterns,
          pattern_size,
          opacity,
          blend_mode,
          remaining_data: remaining_data.into(),
        },
      ))
    }
  }
}

impl ModelMarshal for FxPatternOverlayContent {
  type Header = FxHeader;
  const HEADER_SIZE: usize = 16usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    self.enabled.marshal(&mut w)?;

    let mut pattern_buf = &mut Vec::<u8>::new();
    TypeN::new(&self.patterns).marshal(&mut pattern_buf)?;

    pattern_buf.marshal(&mut w)?;
    self.pattern_size.marshal(&mut w)?;
    self.opacity.marshal(&mut w)?;
    self.blend_mode.marshal(&mut w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(FxHeader {
      data_size: data_size as u64,
      fx_type: FxType::PatternOverlay,
    })
  }
}

/// Content data of unknown Fx.
#[derive(Debug, Clone)]
pub struct FxUnknownContent {
  data_type_value: u8,
  remaining_data: Vec<u8>,
}

impl<'a> FxUnknownContent {
  fn parser(
    data_size: usize,
    data_type_value: u8,
  ) -> impl Parser<&'a [u8], Output = Self, Error = ParseError<&'a [u8]>> + Clone {
    move |input: &'a [u8]| {
      let (rest, remaining_data) = take(data_size).parse(input)?;

      Ok((
        rest,
        Self {
          data_type_value,
          remaining_data: remaining_data.into(),
        },
      ))
    }
  }
}

impl ModelMarshal for FxUnknownContent {
  type Header = FxHeader;
  const HEADER_SIZE: usize = 16usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(FxHeader {
      data_size: data_size as u64,
      fx_type: FxType::Unknown(self.data_type_value),
    })
  }
}

/// Rendering Effect.
/// <https://docs.pixquare.art/pixquare-file/binary-specs#content-7>
#[derive(Debug, Clone)]
pub enum Fx {
  ColorOverlay(FxColorOverlayContent),
  Outline(FxOutlineContent),
  AntiAliasing(FxAntiAliasingContent),
  PatternOverlay(FxPatternOverlayContent),
  Unknown(FxUnknownContent),
}

impl Fx {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (input, header) = FxHeader::parse(input)?;

    match header.fx_type {
      FxType::ColorOverlay => {
        let (input, content) =
          FxColorOverlayContent::parser(header.data_size as usize).parse(input)?;

        Ok((input, Fx::ColorOverlay(content)))
      }
      FxType::Outline => {
        let (input, content) = FxOutlineContent::parser(header.data_size as usize).parse(input)?;

        Ok((input, Fx::Outline(content)))
      }
      FxType::AntiAliasing => {
        let (input, content) =
          FxAntiAliasingContent::parser(header.data_size as usize).parse(input)?;

        Ok((input, Fx::AntiAliasing(content)))
      }
      FxType::PatternOverlay => {
        let (input, content) =
          FxPatternOverlayContent::parser(header.data_size as usize).parse(input)?;

        Ok((input, Fx::PatternOverlay(content)))
      }
      FxType::Unknown(v) => {
        let (input, content) =
          FxUnknownContent::parser(header.data_size as usize, v).parse(input)?;

        Ok((input, Fx::Unknown(content)))
      }
    }
  }

  pub(crate) fn apply(
    &self,
    source: &[ArgbColor],
    canvas_size: &Size,
  ) -> Result<Vec<ArgbColor>, ArtworkOperationError> {
    match self {
      Self::ColorOverlay(content) => content.apply(source),
      Self::Outline(content) => content.apply(source, canvas_size),
      Self::AntiAliasing(content) => content.apply(source, canvas_size),
      Self::PatternOverlay(content) => content.apply(source, canvas_size),
      Self::Unknown(_) => Ok(source.into()),
    }
  }
}

impl Marshal for Fx {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    match self {
      Fx::ColorOverlay(content) => {
        content.marshal(w)?;
      }
      Fx::Outline(content) => {
        content.marshal(w)?;
      }
      Fx::AntiAliasing(content) => {
        content.marshal(w)?;
      }
      Fx::PatternOverlay(content) => {
        content.marshal(w)?;
      }
      Fx::Unknown(content) => {
        content.marshal(w)?;
      }
    }

    Ok(())
  }
}

/// The core model of [`MagicLayer`].
///
/// <https://docs.pixquare.art/pixquare-file/binary-specs#magic>
#[derive(Debug, Clone)]
pub enum Magic {
  Parallax(MagicParallaxContent),
  Skewing(MagicSkewingContent),
  Tween(MagicTweenContent),
  Wave(MagicWaveContent),
}

impl Magic {
  pub(crate) fn apply(&self, target: &mut [ArgbColor], canvas_size: &Size, frame_index: usize) {
    match self {
      Magic::Parallax(content) => content.apply(target, canvas_size, frame_index),
      Magic::Skewing(content) => content.apply(target, canvas_size, frame_index),
      Magic::Tween(content) => content.apply(target, canvas_size, frame_index),
      Magic::Wave(content) => content.apply(target, canvas_size, frame_index),
    }
  }

  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (input, property_type) = le_u16(input)?;

    match property_type {
      0 => {
        let (input, content) = MagicParallaxContent::parse(input)?;

        Ok((input, Self::Parallax(content)))
      }
      1 => {
        let (input, content) = MagicSkewingContent::parse(input)?;

        Ok((input, Self::Skewing(content)))
      }
      2 => {
        let (input, content) = MagicTweenContent::parse(input)?;

        Ok((input, Self::Tween(content)))
      }
      3 => {
        let (input, content) = MagicWaveContent::parse(input)?;

        Ok((input, Self::Wave(content)))
      }
      _ => Err(nom::Err::Error(ParseError::InvalidMagicType)),
    }
  }
}

impl Marshal for Magic {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    match self {
      Self::Parallax(content) => content.marshal(w)?,
      Self::Skewing(content) => content.marshal(w)?,
      Self::Tween(content) => content.marshal(w)?,
      Self::Wave(content) => content.marshal(w)?,
    }

    Ok(())
  }
}

/// Content data of parallax for magic.
#[derive(Debug, Clone)]
pub struct MagicParallaxContent {
  pub id: String,
  pub enabled: bool,
  pub x: i32,
  pub y: i32,
  /// Always 0 for now.
  pub _unused: u8,
}

impl MagicParallaxContent {
  fn apply(&self, target: &mut [ArgbColor], canvas_size: &Size, frame_index: usize) {
    if !self.enabled {
      return;
    }
    let source = target.to_vec();
    target.fill(ArgbColor::TRANSPARENT);
    let offset_x = self.x as i64 * frame_index as i64;
    let offset_y = self.y as i64 * frame_index as i64;

    wrapping_move_pixels_from_index(&source, target, canvas_size, offset_x, offset_y);
  }

  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, (id, enabled, x, y, _unused)) =
      (string, bool, le_i32, le_i32, le_u8).parse(input)?;

    Ok((
      rest,
      Self {
        id,
        enabled,
        x,
        y,
        _unused,
      },
    ))
  }
}

impl Marshal for MagicParallaxContent {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    let magic_type: u16 = 0;
    magic_type.marshal(w)?;
    let _ = self.id.marshal(w)?;
    self.enabled.marshal(w)?;
    self.x.marshal(w)?;
    self.y.marshal(w)?;
    self._unused.marshal(w)?;

    Ok(())
  }
}

/// Content data of skewing for magic.
#[derive(Debug, Clone)]
pub struct MagicSkewingContent {
  pub id: String,
  pub enabled: bool,
  pub axis: Axis,
  pub step: i32,
  pub size: u32,
  pub count: u32,
}

impl MagicSkewingContent {
  fn apply(&self, target: &mut [ArgbColor], canvas_size: &Size, frame_index: usize) {
    if !self.enabled {
      return;
    }
    let source = target.to_vec();
    target.fill(ArgbColor::TRANSPARENT);

    match self.axis {
      Axis::Vertical => {
        let Some(base_x) = self.find_first_pixel_index(&source, canvas_size) else {
          return;
        };

        for x in (base_x)..canvas_size.width {
          let band = i64::from(x - base_x) / i64::from(self.size) - frame_index as i64;
          let peak = i64::from(self.count);

          let level = if peak == 0 {
            0
          } else {
            let period = peak * 2;
            let phase = band.rem_euclid(period);
            phase.min(period - phase)
          };

          let offset = level * self.step as i64;
          for y in 0..canvas_size.height {
            let source_index = y * canvas_size.width + x;

            move_pixel_from_index(
              &source,
              target,
              source_index as usize,
              canvas_size,
              0,
              offset,
            );
          }
        }
      }
      Axis::Horizontal => {
        let Some(base_y) = self.find_first_pixel_index(&source, canvas_size) else {
          return;
        };

        for y in (base_y)..canvas_size.height {
          let band = i64::from(y - base_y) / i64::from(self.size) - frame_index as i64;
          let peak = i64::from(self.count);

          let level = if peak == 0 {
            0
          } else {
            let period = peak * 2;
            let phase = band.rem_euclid(period);
            phase.min(period - phase)
          };

          let offset = level * self.step as i64;
          for x in 0..canvas_size.width {
            let source_index = y * canvas_size.width + x;

            move_pixel_from_index(
              &source,
              target,
              source_index as usize,
              canvas_size,
              offset,
              0,
            );
          }
        }
      }
      Axis::Unknown(_) => (),
    }
  }

  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, (id, enabled, axis, step, size, count)) = (
      string,
      bool,
      map(le_u8, |v| v.into()),
      le_i32,
      le_u32,
      le_u32,
    )
      .parse(input)?;

    Ok((
      rest,
      Self {
        id,
        enabled,
        axis,
        step,
        size,
        count,
      },
    ))
  }

  fn find_first_pixel_index(&self, source: &[ArgbColor], canvas_size: &Size) -> Option<u32> {
    match self.axis {
      Axis::Vertical => {
        for x in 0..canvas_size.width {
          for y in 0..canvas_size.height {
            let index = y * canvas_size.width + x;

            if source[index as usize].a != 0 {
              return Some(x);
            }
          }
        }

        None
      }
      Axis::Horizontal => {
        for y in 0..canvas_size.height {
          for x in 0..canvas_size.width {
            let index = y * canvas_size.width + x;

            if source[index as usize].a != 0 {
              return Some(y);
            }
          }
        }

        None
      }
      Axis::Unknown(_) => None,
    }
  }
}

impl Marshal for MagicSkewingContent {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    let magic_type: u16 = 1;
    magic_type.marshal(w)?;
    let _ = self.id.marshal(w)?;
    self.enabled.marshal(w)?;
    self.axis.marshal(w)?;
    self.step.marshal(w)?;
    self.size.marshal(w)?;
    self.count.marshal(w)?;

    Ok(())
  }
}

/// Content data of tween for magic.
#[derive(Debug, Clone)]
pub struct MagicTweenContent {
  pub id: String,
  pub enabled: bool,
  pub curve: Curve,
  pub properties: Vec<MagicProperty>,
  pub frame_count: u32,
  pub auto_reverse: bool,
  pub loop_count: u32,
}

impl MagicTweenContent {
  fn apply(&self, target: &mut [ArgbColor], canvas_size: &Size, frame_index: usize) {
    if !self.enabled {
      return;
    }

    let cycle_len = if self.auto_reverse {
      2 * (u64::from(self.frame_count) - 1)
    } else {
      u64::from(self.frame_count)
    };
    let loop_count = frame_index as u64 / cycle_len;
    let frame_step = frame_index as u64 % cycle_len;
    let progress = if self.loop_count != 0 && loop_count >= u64::from(self.loop_count) {
      if self.auto_reverse { 0. } else { 1. }
    } else if self.auto_reverse {
      if frame_step > u64::from(self.frame_count - 1) {
        (2 * u64::from(self.frame_count - 1) - frame_step) as f64 / f64::from(self.frame_count - 1)
      } else {
        frame_step as f64 / f64::from(self.frame_count - 1)
      }
    } else {
      frame_step as f64 / f64::from(self.frame_count - 1)
    };

    let progress = self.curve.calc(progress);
    for property in &self.properties {
      property.apply(target, canvas_size, progress);
    }
  }

  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, (id, enabled, curve, properties, frame_count, auto_reverse, loop_count)) = (
      string,
      bool,
      map(le_u16, |v| v.into()),
      array_type(MagicProperty::parse),
      le_u32,
      bool,
      le_u32,
    )
      .parse(input)?;

    Ok((
      rest,
      Self {
        id,
        enabled,
        curve,
        properties,
        frame_count,
        auto_reverse,
        loop_count,
      },
    ))
  }
}

impl Marshal for MagicTweenContent {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    let magic_type: u16 = 2;
    magic_type.marshal(w)?;
    let _ = self.id.marshal(w)?;
    self.enabled.marshal(w)?;
    self.curve.marshal(w)?;
    self.properties.marshal(w)?;
    self.frame_count.marshal(w)?;
    self.auto_reverse.marshal(w)?;
    self.loop_count.marshal(w)?;

    Ok(())
  }
}

/// Content data of wave for magic.
#[derive(Debug, Clone)]
pub struct MagicWaveContent {
  pub id: String,
  pub enabled: bool,
  pub size: u32,
  pub step: u32,
  pub angle: f32,
  pub frame_count: u32,
}

impl MagicWaveContent {
  fn apply(&self, target: &mut [ArgbColor], canvas_size: &Size, frame_index: usize) {
    if !self.enabled {
      return;
    }
    let source = target.to_vec();
    target.fill(ArgbColor::TRANSPARENT);

    let vec_x = f64::from(self.angle).cos();
    let vec_y = f64::from(self.angle).sin();
    let start_phase = 0.;
    let frame_phase =
      std::f64::consts::TAU * f64::from(frame_index as u32) / f64::from(self.frame_count);

    let d = |phase: f64| {
      let a = 0.75;
      let b = 0.25;
      let delta = -std::f64::consts::PI / 12.;

      a * phase.sin() + b * (2. * phase + delta).cos()
    };

    for x in 0..canvas_size.width {
      for y in 0..canvas_size.height {
        let u = f64::from(x) * vec_x + f64::from(y) * vec_y;
        let pos_phase = std::f64::consts::TAU * u / f64::from(self.size);
        let phase = pos_phase - frame_phase + start_phase;
        let displacement = d(phase);

        let source_x = f64::from(x) + f64::from(self.step) * displacement * vec_x;
        let source_y = f64::from(y) + f64::from(self.step) * displacement * vec_y;

        let normalized_source_x =
          (source_x.round() as usize).clamp(0, (canvas_size.width - 1) as usize);
        let normalized_source_y =
          (source_y.round() as usize).clamp(0, (canvas_size.height - 1) as usize);
        copy_pixel(
          &source,
          target,
          canvas_size,
          normalized_source_x,
          normalized_source_y,
          x as usize,
          y as usize,
        );
      }
    }
  }

  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, (id, enabled, size, step, angle, frame_count)) =
      (string, bool, le_u32, le_u32, le_f32, le_u32).parse(input)?;

    Ok((
      rest,
      Self {
        id,
        enabled,
        size,
        step,
        angle,
        frame_count,
      },
    ))
  }
}

impl Marshal for MagicWaveContent {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    let magic_type: u16 = 3;
    magic_type.marshal(w)?;
    let _ = self.id.marshal(w)?;
    self.enabled.marshal(w)?;
    self.size.marshal(w)?;
    self.step.marshal(w)?;
    self.angle.marshal(w)?;
    self.frame_count.marshal(w)?;

    Ok(())
  }
}

/// Property data of Magic.
///
/// <https://docs.pixquare.art/pixquare-file/binary-specs#magic>
#[derive(Debug, Clone, Copy)]
pub enum MagicProperty {
  ColorAdjustment(MagicPropertyColorAdjustmentContent),
  Displacement(MagicPropertyDisplacementContent),
  Scale(MagicPropertyScaleContent),
  Rotation(MagicPropertyRotationContent),
}

impl MagicProperty {
  fn apply(&self, target: &mut [ArgbColor], canvas_size: &Size, progress: f64) {
    match self {
      MagicProperty::ColorAdjustment(content) => content.apply(target, canvas_size, progress),
      MagicProperty::Displacement(content) => content.apply(target, canvas_size, progress),
      MagicProperty::Scale(content) => content.apply(target, canvas_size, progress),
      MagicProperty::Rotation(content) => content.apply(target, canvas_size, progress),
    }
  }

  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (input, property_type) = le_u16(input)?;

    match property_type {
      0 => {
        let (input, content) = MagicPropertyColorAdjustmentContent::parse(input)?;

        Ok((input, Self::ColorAdjustment(content)))
      }
      1 => {
        let (input, content) = MagicPropertyDisplacementContent::parse(input)?;

        Ok((input, Self::Displacement(content)))
      }
      2 => {
        let (input, content) = MagicPropertyScaleContent::parse(input)?;

        Ok((input, Self::Scale(content)))
      }
      3 => {
        let (input, content) = MagicPropertyRotationContent::parse(input)?;

        Ok((input, Self::Rotation(content)))
      }
      _ => Err(nom::Err::Error(ParseError::InvalidMagicPropertyType)),
    }
  }
}

impl Marshal for MagicProperty {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    match self {
      Self::ColorAdjustment(content) => content.marshal(w)?,
      Self::Displacement(content) => content.marshal(w)?,
      Self::Scale(content) => content.marshal(w)?,
      Self::Rotation(content) => content.marshal(w)?,
    }

    Ok(())
  }
}

/// Content data of color adjustment for magic property.
#[derive(Debug, Clone, Copy)]
pub struct MagicPropertyColorAdjustmentContent {
  /// Hue or Red.
  pub first_value: f32,
  /// Saturation or Green.
  pub second_value: f32,
  /// Value, Lightness, or Blue.
  pub third_value: f32,
  pub alpha_shift: f32,
  pub tone: Tone,
  pub color_space: ColorSpace,
}

impl MagicPropertyColorAdjustmentContent {
  fn apply(&self, target: &mut [ArgbColor], _canvas_size: &Size, progress: f64) {
    let source = target.to_vec();
    target.fill(ArgbColor::TRANSPARENT);

    let angle_interpolate = |angle: f32, v: f32, progress: f32| {
      (angle + v * std::f32::consts::TAU * progress).rem_euclid(std::f32::consts::TAU)
    };
    let component_interpolate = |c: f32, v: f32, progress: f32| {
      if v < 0. {
        (c * (1. + v * progress)).clamp(0., 1.)
      } else {
        (c + (1. - c) * v * progress).clamp(0., 1.)
      }
    };

    for (index, pixel) in source.iter().enumerate() {
      if pixel.a == 0 {
        continue;
      }

      if !self.tone.is_target(pixel) {
        target[index] = *pixel;
        continue;
      }

      match self.color_space {
        ColorSpace::RGB => {
          let straight = pixel.to_straight_alpha().to_color();
          let mut next_color = straight;
          next_color.r = component_interpolate(straight.r, self.first_value, progress as f32);
          next_color.g = component_interpolate(straight.g, self.second_value, progress as f32);
          next_color.b = component_interpolate(straight.b, self.third_value, progress as f32);
          next_color.a = component_interpolate(straight.a, self.alpha_shift, progress as f32);

          next_color.r *= next_color.a;
          next_color.g *= next_color.a;
          next_color.b *= next_color.a;

          target[index] = ArgbColor::from_color(next_color);
        }
        ColorSpace::HSV => {
          let hsv = pixel.to_hsva();
          let mut next_color = hsv;
          next_color.h = angle_interpolate(hsv.h, self.first_value, progress as f32);
          next_color.s = component_interpolate(hsv.s, self.second_value, progress as f32);
          next_color.v = component_interpolate(hsv.v, self.third_value, progress as f32);
          next_color.a = component_interpolate(hsv.a, self.alpha_shift, progress as f32);

          target[index] = next_color.to_rgba();
        }
        ColorSpace::HSL => {
          let hsl = pixel.to_hsla();
          let mut next_color = hsl;
          next_color.h = angle_interpolate(hsl.h, self.first_value, progress as f32);
          next_color.s = component_interpolate(hsl.s, self.second_value, progress as f32);
          next_color.l = component_interpolate(hsl.l, self.third_value, progress as f32);
          next_color.a = component_interpolate(hsl.a, self.alpha_shift, progress as f32);

          target[index] = next_color.to_rgba();
        }
        ColorSpace::Unknown(_) => {}
      }
    }
  }

  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, (first_value, second_value, third_value, alpha_shift, tone, color_space)) = (
      le_f32,
      le_f32,
      le_f32,
      le_f32,
      map(le_u8, |v| v.into()),
      map(le_u8, |v| v.into()),
    )
      .parse(input)?;

    Ok((
      rest,
      Self {
        first_value,
        second_value,
        third_value,
        alpha_shift,
        tone,
        color_space,
      },
    ))
  }
}

impl Marshal for MagicPropertyColorAdjustmentContent {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    let magic_type: u16 = 0;
    magic_type.marshal(w)?;
    self.first_value.marshal(w)?;
    self.second_value.marshal(w)?;
    self.third_value.marshal(w)?;
    self.alpha_shift.marshal(w)?;
    self.tone.marshal(w)?;
    self.color_space.marshal(w)?;

    Ok(())
  }
}

/// Content data of displacement for magic property.
#[derive(Debug, Clone, Copy)]
pub struct MagicPropertyDisplacementContent {
  pub displacement: Coordinate,
}

impl MagicPropertyDisplacementContent {
  fn apply(&self, target: &mut [ArgbColor], canvas_size: &Size, progress: f64) {
    let source = target.to_vec();
    target.fill(ArgbColor::TRANSPARENT);

    let offset_x = (f64::from(self.displacement.x) * progress).round() as i64;
    let offset_y = (f64::from(self.displacement.y) * progress).round() as i64;

    for x in 0..canvas_size.width {
      for y in 0..canvas_size.height {
        let source_index = y * canvas_size.width + x;

        move_pixel_from_index(
          &source,
          target,
          source_index as usize,
          canvas_size,
          offset_x,
          offset_y,
        );
      }
    }
  }

  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, displacement) = coordinate(input)?;

    Ok((rest, Self { displacement }))
  }
}

impl Marshal for MagicPropertyDisplacementContent {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    let magic_type: u16 = 1;
    magic_type.marshal(w)?;
    self.displacement.marshal(w)?;

    Ok(())
  }
}

/// Content data of scale for magic property.
#[derive(Debug, Clone, Copy)]
pub struct MagicPropertyScaleContent {
  pub top: i32,
  pub bottom: i32,
  pub left: i32,
  pub right: i32,
}

impl MagicPropertyScaleContent {
  fn apply(&self, target: &mut [ArgbColor], canvas_size: &Size, progress: f64) {
    let source = target.to_vec();
    target.fill(ArgbColor::TRANSPARENT);

    let bounding_rect = get_bounding_rect(&source, canvas_size);

    if bounding_rect.left > bounding_rect.right || bounding_rect.top > bounding_rect.bottom {
      return;
    }

    let source_width = bounding_rect.right - bounding_rect.left + 1;
    let source_height = bounding_rect.bottom - bounding_rect.top + 1;
    let top = (f64::from(bounding_rect.top as u32) + f64::from(self.top) * progress).floor();
    let left = (f64::from(bounding_rect.left as u32) + f64::from(self.left) * progress).floor();
    let width = (f64::from(source_width as u32) - f64::from(self.left) * progress
      + f64::from(self.right) * progress)
      .floor();
    let height = (f64::from(source_height as u32) - f64::from(self.top) * progress
      + f64::from(self.bottom) * progress)
      .floor();

    if width < 1. || height < 1. {
      return;
    }

    for y in 0..height as usize {
      for x in 0..width as usize {
        let source_x = ((f64::from(x as u32) + 0.5) * f64::from(source_width as u32) / width)
          .floor()
          + f64::from(bounding_rect.left as u32);
        let source_y = ((f64::from(y as u32) + 0.5) * f64::from(source_height as u32) / height)
          .floor()
          + f64::from(bounding_rect.top as u32);
        let dest_x = left + f64::from(x as u32);
        let dest_y = top + f64::from(y as u32);

        if source_x < 0.
          || source_x > f64::from(canvas_size.width - 1)
          || source_y < 0.
          || source_y > f64::from(canvas_size.height - 1)
          || dest_x < 0.
          || dest_x > f64::from(canvas_size.width - 1)
          || dest_y < 0.
          || dest_y > f64::from(canvas_size.height - 1)
        {
          continue;
        }

        copy_pixel(
          &source,
          target,
          canvas_size,
          source_x as usize,
          source_y as usize,
          dest_x as usize,
          dest_y as usize,
        );
      }
    }
  }

  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, (top, bottom, left, right)) = (le_i32, le_i32, le_i32, le_i32).parse(input)?;

    Ok((
      rest,
      Self {
        top,
        bottom,
        left,
        right,
      },
    ))
  }
}

impl Marshal for MagicPropertyScaleContent {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    let magic_type: u16 = 2;
    magic_type.marshal(w)?;
    self.top.marshal(w)?;
    self.bottom.marshal(w)?;
    self.left.marshal(w)?;
    self.right.marshal(w)?;

    Ok(())
  }
}

/// Content data of rotation for magic property.
#[derive(Debug, Clone, Copy)]
pub struct MagicPropertyRotationContent {
  pub angle: f32,
}

impl MagicPropertyRotationContent {
  fn apply(&self, target: &mut [ArgbColor], canvas_size: &Size, progress: f64) {
    let source = target.to_vec();
    target.fill(ArgbColor::TRANSPARENT);

    let center = Self::calc_bounding_center(&source, canvas_size);
    let angle = f64::from(self.angle) * progress;
    let (sin, cos) = angle.sin_cos();

    for y in 0..canvas_size.height as usize {
      for x in 0..canvas_size.width as usize {
        let dx = f64::from(x as u32) - center.0;
        let dy = f64::from(y as u32) - center.1;

        let source_x = (center.0 + dx * cos + dy * sin).round();
        let source_y = (center.1 - dx * sin + dy * cos).round();

        if source_x < 0.
          || source_x > f64::from(canvas_size.width - 1)
          || source_y < 0.
          || source_y > f64::from(canvas_size.height - 1)
        {
          continue;
        }

        copy_pixel(
          &source,
          target,
          canvas_size,
          source_x as usize,
          source_y as usize,
          x,
          y,
        );
      }
    }
  }

  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, angle) = le_f32.parse(input)?;

    Ok((rest, Self { angle }))
  }

  fn calc_bounding_center(source: &[ArgbColor], canvas_size: &Size) -> (f64, f64) {
    let rect = get_bounding_rect(source, canvas_size);

    let x_center = (f64::from(rect.right as u32) - f64::from(rect.left as u32)) / 2.
      + f64::from(rect.left as u32);
    let y_center = (f64::from(rect.bottom as u32) - f64::from(rect.top as u32)) / 2.
      + f64::from(rect.top as u32);

    (x_center, y_center)
  }
}

impl Marshal for MagicPropertyRotationContent {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    let magic_type: u16 = 3;
    magic_type.marshal(w)?;
    self.angle.marshal(w)?;

    Ok(())
  }
}

/// Header data of Entry.
/// 16 bytes
/// <https://docs.pixquare.art/pixquare-file/binary-specs#header-16-bytes-4>
#[derive(Debug)]
struct EntryHeader {
  /// Total size of this model.
  data_size: u32,
  /// Entry type.
  entry_type: EntryType,
}

impl EntryHeader {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, input) = take(16usize).parse(input)?;

    let (_input, (data_size, entry_type)) = (le_u32, map(le_u8, |b| b.into())).parse(input)?;

    Ok((
      rest,
      Self {
        data_size,
        entry_type,
      },
    ))
  }
}

impl Marshal for EntryHeader {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    self.data_size.marshal(w)?;
    self.entry_type.marshal(w)?;

    Ok(())
  }
}

/// Represents an entry in the artwork (layer, group, etc.), but doesn't have any actual data of the entry.
/// <https://docs.pixquare.art/pixquare-file/binary-specs#content-8>
#[derive(Debug, Clone)]
pub struct Entry {
  /// ID length.
  pub id_len: u8,
  /// ID.
  /// This ID is the same as the ID of `Layer`, `ReferenceLayer`, `Group`, and `TilemapLayer`.
  pub id: String,
  /// Entry type.
  pub entry_type: EntryType,
  remaining_data: Vec<u8>,
}

impl Entry {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (input, header) = EntryHeader::parse(input)?;
    let (rest, input) = take(header.data_size).parse(input)?;

    let (input, id_len) = le_u8(input)?;
    let (remaining_data, id) = dumb_string(id_len as usize).parse(input)?;

    Ok((
      rest,
      Self {
        id_len,
        id: id.to_string(),
        entry_type: header.entry_type,
        remaining_data: remaining_data.into(),
      },
    ))
  }
}

impl ModelMarshal for Entry {
  type Header = EntryHeader;
  const HEADER_SIZE: usize = 16usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    self.id_len.marshal(&mut w)?;
    DumbString::new(self.id.clone()).marshal(&mut w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(EntryHeader {
      data_size: data_size as u32,
      entry_type: self.entry_type,
    })
  }
}

/// Header data of Layer.
/// 32 bytes
/// <https://docs.pixquare.art/pixquare-file/binary-specs#header-32-bytes-4>
#[derive(Debug)]
struct LayerHeader {
  data_size: u32,
  id_len: u8,
  name_len: u8,
  _compat: OptionSet<u8>,
}

impl LayerHeader {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, input) = take(32usize).parse(input)?;

    let (_input, (data_size, id_len, name_len, _compat)) =
      (le_u32, le_u8, le_u8, option_set_u8).parse(input)?;

    Ok((
      rest,
      Self {
        data_size,
        id_len,
        name_len,
        _compat,
      },
    ))
  }
}

impl Marshal for LayerHeader {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    self.data_size.marshal(w)?;
    self.id_len.marshal(w)?;
    self.name_len.marshal(w)?;
    self._compat.marshal(w)?;

    Ok(())
  }
}

/// A layer with all data.
/// <https://docs.pixquare.art/pixquare-file/binary-specs#content-9>
#[derive(Debug, Clone)]
pub struct Layer {
  /// ID.
  /// The length is specified in the header.
  /// This is the same ID as the one in `Entry`.
  pub id: String,
  /// Name.
  /// The length is specified in the header.
  pub name: String,
  /// Frames of this layer.
  pub frames: Vec<Frame>,
  pub opacity: f16,
  pub visible: bool,
  pub locked: bool,
  pub selected: bool,
  pub alpha_locked: bool,
  /// Default: Normal
  pub blend_mode: BlendMode,
  /// Default: false
  pub linked: bool,
  /// Cropping masks, sorted in the actual order.
  /// A higher index means being above.
  /// Default: []
  pub cropping_masks: Vec<Entry>,
  /// Clipping masks, sorted in the actual order.
  /// A higher index means being above.
  /// Default: []
  pub clipping_masks: Vec<Entry>,
  /// Default: (0, 0, 0, 0)
  pub color: ArgbColor,
  /// Default: []
  pub fxs: Vec<Fx>,
  remaining_data: Vec<u8>,
}

impl Layer {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (input, header) = LayerHeader::parse(input)?;
    let (rest, input) = take(header.data_size as usize).parse(input)?;

    let (
      remaining_data,
      (
        id,
        name,
        frames,
        opacity,
        visible,
        locked,
        selected,
        alpha_locked,
        blend_mode,
        linked,
        cropping_masks,
        clipping_masks,
        color,
        fxs,
      ),
    ) = (
      dumb_string(header.id_len as usize),
      dumb_string(header.name_len as usize),
      array_type(Frame::parse),
      float16,
      bool,
      bool,
      bool,
      bool,
      blend_mode,
      bool,
      array_type(Entry::parse),
      array_type(Entry::parse),
      argb_color,
      array_type(Fx::parse),
    )
      .parse(input)?;

    Ok((
      rest,
      Self {
        id: id.to_string(),
        name: name.to_string(),
        frames,
        opacity,
        visible,
        locked,
        selected,
        alpha_locked,
        blend_mode,
        linked,
        cropping_masks,
        clipping_masks,
        color,
        fxs,
        remaining_data: remaining_data.into(),
      },
    ))
  }
}

impl ModelMarshal for Layer {
  type Header = LayerHeader;
  const HEADER_SIZE: usize = 32usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    let id_len = self.id.len();
    let name_len = self.name.len();

    DumbString::new(self.id.clone()).marshal(&mut w)?;
    DumbString::new(self.name.clone()).marshal(&mut w)?;
    self.frames.marshal(&mut w)?;
    self.opacity.marshal(&mut w)?;
    self.visible.marshal(&mut w)?;
    self.locked.marshal(&mut w)?;
    self.selected.marshal(&mut w)?;
    self.alpha_locked.marshal(&mut w)?;
    self.blend_mode.marshal(&mut w)?;
    self.linked.marshal(&mut w)?;
    self.cropping_masks.marshal(&mut w)?;
    self.clipping_masks.marshal(&mut w)?;
    self.color.marshal(&mut w)?;
    self.fxs.marshal(&mut w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(LayerHeader {
      data_size: data_size as u32,
      id_len: id_len as u8,
      name_len: name_len as u8,
      _compat: OptionSet::<u8>::new(0b00001111),
    })
  }
}

/// Header data of Group.
/// 32 bytes
/// <https://docs.pixquare.art/pixquare-file/binary-specs#header-32-bytes-5>
#[derive(Debug)]
struct GroupHeader {
  /// Size of this model.
  pub data_size: u32,
  /// ID length.
  pub id_len: u8,
  /// Name length.
  pub name_len: u8,
  /// Backward compatibility, always 0b00001111.
  pub _compat: OptionSet<u8>,
}

impl GroupHeader {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, input) = take(32usize).parse(input)?;

    let (_input, (data_size, id_len, name_len, _compat)) =
      (le_u32, le_u8, le_u8, option_set_u8).parse(input)?;

    Ok((
      rest,
      Self {
        data_size,
        id_len,
        name_len,
        _compat,
      },
    ))
  }
}

impl Marshal for GroupHeader {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    self.data_size.marshal(w)?;
    self.id_len.marshal(w)?;
    self.name_len.marshal(w)?;
    self._compat.marshal(w)?;

    Ok(())
  }
}

/// A group with all data.
#[derive(Debug, Clone)]
pub struct Group {
  /// ID.
  /// This is the same ID as the one in `Entry`.
  pub id: String,
  /// Name.
  pub name: String,
  /// Child entries, sorted in the actual order.
  /// A higher index means being above.
  pub child_entries: Vec<Entry>,
  pub opacity: f16,
  pub visible: bool,
  pub content_locked: bool,
  pub selected: bool,
  pub alpha_locked: bool,
  /// Default: true.
  pub expanded: bool,
  /// Cropping masks, sorted in the actual order.
  /// A higher index means being above.
  /// Default: [].
  pub cropping_masks: Vec<Entry>,
  /// Clipping masks, sorted in the actual order.
  /// A higher index means being above.
  /// Default: [].
  pub clipping_masks: Vec<Entry>,
  /// Color.
  /// Default: (0, 0, 0, 0).
  pub color: ArgbColor,
  pub blend_mode: BlendMode,
  remaining_data: Vec<u8>,
}

impl Group {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (input, header) = GroupHeader::parse(input)?;
    let (rest, input) = take(header.data_size).parse(input)?;

    let (
      remaining_data,
      (
        id,
        name,
        child_entries,
        opacity,
        visible,
        content_locked,
        selected,
        alpha_locked,
        expanded,
        cropping_masks,
        clipping_masks,
        color,
        blend_mode,
      ),
    ) = (
      dumb_string(header.id_len as usize),
      dumb_string(header.name_len as usize),
      array_type(Entry::parse),
      float16,
      bool,
      bool,
      bool,
      bool,
      bool,
      array_type(Entry::parse),
      array_type(Entry::parse),
      argb_color,
      blend_mode,
    )
      .parse(input)?;

    Ok((
      rest,
      Self {
        id: id.to_string(),
        name: name.to_string(),
        child_entries,
        opacity,
        visible,
        content_locked,
        selected,
        alpha_locked,
        expanded,
        cropping_masks,
        clipping_masks,
        color,
        blend_mode,
        remaining_data: remaining_data.into(),
      },
    ))
  }
}

impl ModelMarshal for Group {
  type Header = GroupHeader;
  const HEADER_SIZE: usize = 32usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    let id_len = self.id.len();
    let name_len = self.name.len();

    DumbString::new(self.id.clone()).marshal(&mut w)?;
    DumbString::new(self.name.clone()).marshal(&mut w)?;
    self.child_entries.marshal(&mut w)?;
    self.opacity.marshal(&mut w)?;
    self.visible.marshal(&mut w)?;
    self.content_locked.marshal(&mut w)?;
    self.selected.marshal(&mut w)?;
    self.alpha_locked.marshal(&mut w)?;
    self.expanded.marshal(&mut w)?;
    self.cropping_masks.marshal(&mut w)?;
    self.clipping_masks.marshal(&mut w)?;
    self.color.marshal(&mut w)?;
    self.blend_mode.marshal(w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    Ok(GroupHeader {
      data_size: w.written_bytes() as u32,
      id_len: id_len as u8,
      name_len: name_len as u8,
      _compat: OptionSet::<u8>::new(0b00001111),
    })
  }
}

/// Header data of ReferenceLayer.
/// 32 bytes
/// <https://docs.pixquare.art/pixquare-file/binary-specs#header-32-bytes-6>
#[derive(Debug)]
struct ReferenceLayerHeader {
  /// Size of this model.
  data_size: u32,
  /// Length of PNG data.
  png_data_len: u64,
  /// ID length.
  id_len: u8,
  /// Name length.
  name_len: u8,
}

impl ReferenceLayerHeader {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, input) = take(32usize).parse(input)?;

    let (_input, (data_size, png_data_len, id_len, name_len)) =
      (le_u32, le_u64, le_u8, le_u8).parse(input)?;

    Ok((
      rest,
      Self {
        data_size,
        png_data_len,
        id_len,
        name_len,
      },
    ))
  }
}

impl Marshal for ReferenceLayerHeader {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    self.data_size.marshal(w)?;
    self.png_data_len.marshal(w)?;
    self.id_len.marshal(w)?;
    self.name_len.marshal(w)?;

    Ok(())
  }
}

/// A reference layer with all data.
/// <https://docs.pixquare.art/pixquare-file/binary-specs#content-11>
#[derive(Debug, Clone)]
pub struct ReferenceLayer {
  /// ID.
  /// The length is specified in the header.
  /// This is the same ID as the one in `Entry`.
  pub id: String,
  /// PNG data of the reference image.
  /// Length is specified in the header.
  pub png_data: Vec<u8>,
  /// Name.
  /// The length is specified in the header.
  pub name: String,
  pub opacity: f16,
  pub visible: bool,
  pub selected: bool,
  pub bounds: Rect,
  /// Rotation angle in radians.
  /// Default: 0
  pub angle: f32,
  /// Default: (0, 0, 0, 0)
  pub color: ArgbColor,
  /// Flip axes.
  /// `OptionSet<UInt8>`
  /// Default: 0
  pub flip_axes: FlipAxes,
  remaining_data: Vec<u8>,
}

impl ReferenceLayer {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (input, header) = ReferenceLayerHeader::parse(input)?;
    let (rest, input) = take(header.data_size).parse(input)?;

    let (
      remaining_data,
      (id, png_data, name, opacity, visible, selected, bounds, angle, color, flip_axes_bin),
    ) = (
      dumb_string(header.id_len as usize),
      take(header.png_data_len as usize),
      dumb_string(header.name_len as usize),
      float16,
      bool,
      bool,
      rect,
      le_f32,
      argb_color,
      option_set_u8,
    )
      .parse(input)?;

    Ok((
      rest,
      Self {
        id: id.to_string(),
        png_data: png_data.into(),
        name: name.to_string(),
        opacity,
        visible,
        selected,
        bounds,
        angle,
        color,
        flip_axes: FlipAxes {
          horizontal: flip_axes_bin.n_flag(0),
          vertical: flip_axes_bin.n_flag(1),
        },
        remaining_data: remaining_data.into(),
      },
    ))
  }
}

impl ModelMarshal for ReferenceLayer {
  type Header = ReferenceLayerHeader;
  const HEADER_SIZE: usize = 32usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    let id_len = self.id.len();
    let data_len = self.png_data.len();
    let name_len = self.name.len();

    DumbString::new(self.id.clone()).marshal(&mut w)?;
    TypeN::new(&self.png_data).marshal(&mut w)?;
    DumbString::new(self.name.clone()).marshal(&mut w)?;
    self.opacity.marshal(&mut w)?;
    self.visible.marshal(&mut w)?;
    self.selected.marshal(&mut w)?;
    self.bounds.marshal(&mut w)?;
    self.angle.marshal(&mut w)?;
    self.color.marshal(&mut w)?;
    self.flip_axes.marshal(&mut w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(ReferenceLayerHeader {
      data_size: data_size as u32,
      png_data_len: data_len as u64,
      id_len: id_len as u8,
      name_len: name_len as u8,
    })
  }
}

/// Header data of TilemapLayer.
/// 32 bytes
/// <https://docs.pixquare.art/pixquare-file/binary-specs#header-32-bytes-7>
#[derive(Debug)]
struct TilemapLayerHeader {
  /// Size of this model.
  data_size: u32,
}

impl TilemapLayerHeader {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, input) = take(32usize).parse(input)?;

    let (_input, data_size) = le_u32.parse(input)?;

    Ok((rest, Self { data_size }))
  }
}

impl Marshal for TilemapLayerHeader {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    self.data_size.marshal(w)?;

    Ok(())
  }
}

/// <https://docs.pixquare.art/pixquare-file/binary-specs#content-12>
#[derive(Debug, Clone)]
pub struct TilemapLayer {
  /// ID.
  /// This is the same ID as the one in `Entry`.
  pub id: String,
  pub tileset_id: String,
  pub name: String,
  /// Frames of this tilemap layer.
  pub frames: Vec<Frame>,
  pub opacity: f16,
  pub visible: bool,
  pub locked: bool,
  pub selected: bool,
  pub alpha_locked: bool,
  /// Default: Normal
  pub blend_mode: BlendMode,
  /// Default: false
  pub linked: bool,
  /// Default: (0, 0, 0, 0)
  pub color: ArgbColor,
  remaining_data: Vec<u8>,
}

impl TilemapLayer {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (input, header) = TilemapLayerHeader::parse(input)?;
    let (rest, input) = take(header.data_size as usize).parse(input)?;

    let (
      remaining_content,
      (
        id,
        tileset_id,
        name,
        frames,
        opacity,
        visible,
        locked,
        selected,
        alpha_locked,
        blend_mode,
        linked,
        color,
      ),
    ) = (
      string,
      string,
      string,
      array_type(Frame::parse),
      float16,
      bool,
      bool,
      bool,
      bool,
      blend_mode,
      bool,
      argb_color,
    )
      .parse(input)?;

    Ok((
      rest,
      Self {
        id: id.to_string(),
        tileset_id: tileset_id.to_string(),
        name: name.to_string(),
        frames,
        opacity,
        visible,
        locked,
        selected,
        alpha_locked,
        blend_mode,
        linked,
        color,
        remaining_data: remaining_content.into(),
      },
    ))
  }
}

impl ModelMarshal for TilemapLayer {
  type Header = TilemapLayerHeader;
  const HEADER_SIZE: usize = 32usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    let _ = self.id.marshal(&mut w)?;
    let _ = self.tileset_id.marshal(&mut w)?;
    let _ = self.name.marshal(&mut w)?;
    self.frames.marshal(&mut w)?;
    self.opacity.marshal(&mut w)?;
    self.visible.marshal(&mut w)?;
    self.locked.marshal(&mut w)?;
    self.selected.marshal(&mut w)?;
    self.alpha_locked.marshal(&mut w)?;
    self.blend_mode.marshal(&mut w)?;
    self.linked.marshal(&mut w)?;
    self.color.marshal(&mut w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(TilemapLayerHeader {
      data_size: data_size as u32,
    })
  }
}

/// Header data of MagicLayer.
///
/// 32 bytes
#[derive(Debug)]
struct MagicLayerHeader {
  data_size: u32,
}

impl MagicLayerHeader {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, input) = take(32usize).parse(input)?;

    let (_input, data_size) = le_u32.parse(input)?;

    Ok((rest, Self { data_size }))
  }
}

impl Marshal for MagicLayerHeader {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    self.data_size.marshal(w)?;

    Ok(())
  }
}

/// A magic layer with all data.
///
/// <https://docs.pixquare.art/pixquare-file/binary-specs#magic-layer>
#[derive(Debug, Clone)]
pub struct MagicLayer {
  /// ID.
  /// The length is specified in the header.
  /// This is the same ID as the one in `Entry`.
  pub id: String,
  /// Name.
  /// The length is specified in the header.
  pub name: String,
  /// Frames of this magic layer.
  pub frames: Vec<Frame>,
  pub opacity: f16,
  pub visible: bool,
  pub locked: bool,
  pub selected: bool,
  pub alpha_locked: bool,
  /// Default: Normal
  pub blend_mode: BlendMode,
  /// Cropping masks, sorted in the actual order.
  /// A higher index means being above.
  /// Default: []
  pub cropping_masks: Vec<Entry>,
  /// Clipping masks, sorted in the actual order.
  /// A higher index means being above.
  /// Default: []
  pub clipping_masks: Vec<Entry>,
  /// Default: (0, 0, 0, 0)
  pub color: ArgbColor,
  /// Default: []
  pub fxs: Vec<Fx>,
  /// Default: []
  pub magics: Vec<Magic>,
  remaining_data: Vec<u8>,
}

impl MagicLayer {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (input, header) = MagicLayerHeader::parse(input)?;
    let (rest, input) = take(header.data_size as usize).parse(input)?;

    let (
      remaining_data,
      (
        id,
        name,
        frames,
        opacity,
        visible,
        locked,
        selected,
        alpha_locked,
        blend_mode,
        cropping_masks,
        clipping_masks,
        color,
        fxs,
        magics,
      ),
    ) = (
      string,
      string,
      array_type(Frame::parse),
      float16,
      bool,
      bool,
      bool,
      bool,
      blend_mode,
      array_type(Entry::parse),
      array_type(Entry::parse),
      argb_color,
      array_type(Fx::parse),
      array_type(Magic::parse),
    )
      .parse(input)?;

    Ok((
      rest,
      Self {
        id: id.to_string(),
        name: name.to_string(),
        frames,
        opacity,
        visible,
        locked,
        selected,
        alpha_locked,
        blend_mode,
        cropping_masks,
        clipping_masks,
        color,
        fxs,
        magics,
        remaining_data: remaining_data.into(),
      },
    ))
  }
}

impl ModelMarshal for MagicLayer {
  type Header = MagicLayerHeader;
  const HEADER_SIZE: usize = 32usize;

  fn write_data<W: CountingWrite>(&self, w: &mut W) -> PMResult<Self::Header> {
    let _ = self.id.marshal(w)?;
    let _ = self.name.marshal(w)?;
    self.frames.marshal(w)?;
    self.opacity.marshal(w)?;
    self.visible.marshal(w)?;
    self.locked.marshal(w)?;
    self.selected.marshal(w)?;
    self.alpha_locked.marshal(w)?;
    self.blend_mode.marshal(w)?;
    self.cropping_masks.marshal(w)?;
    self.clipping_masks.marshal(w)?;
    self.color.marshal(w)?;
    self.fxs.marshal(w)?;
    self.magics.marshal(w)?;
    TypeN::new(&self.remaining_data).marshal(w)?;

    let data_size = w.written_bytes();
    Ok(MagicLayerHeader {
      data_size: data_size as u32,
    })
  }
}

/// Header data of Stats.
/// 16 bytes
/// <https://docs.pixquare.art/pixquare-file/binary-specs#header-16-bytes-5>
#[derive(Debug)]
struct StatsHeader {
  data_size: u16,
}

impl StatsHeader {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, input) = take(16usize).parse(input)?;

    let (_input, data_size) = le_u16.parse(input)?;

    Ok((rest, Self { data_size }))
  }
}

impl Marshal for StatsHeader {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    self.data_size.marshal(w)?;

    Ok(())
  }
}

/// Contains data like time spent on this file, stroke count, etc.
/// Default: Empty stat, everything is 0
/// <https://docs.pixquare.art/pixquare-file/binary-specs#content-13>
#[derive(Debug, Clone)]
pub struct Stats {
  /// Time spent in seconds.
  pub spent: u32,
  /// Default: 0
  pub stroke_count: u32,
  /// Default: 0
  pub undos_count: u32,
  /// Default: 0
  pub redos_count: u32,
  remaining_data: Vec<u8>,
}

impl Stats {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (input, header) = StatsHeader::parse(input)?;
    let (rest, input) = take(header.data_size as usize).parse(input)?;

    let (remaining_data, (spent, stroke_count, undos_count, redos_count)) =
      (le_u32, le_u32, le_u32, le_u32).parse(input)?;

    Ok((
      rest,
      Self {
        spent,
        stroke_count,
        undos_count,
        redos_count,
        remaining_data: remaining_data.into(),
      },
    ))
  }
}

impl ModelMarshal for Stats {
  type Header = StatsHeader;
  const HEADER_SIZE: usize = 16usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    self.spent.marshal(&mut w)?;
    self.stroke_count.marshal(&mut w)?;
    self.undos_count.marshal(&mut w)?;
    self.redos_count.marshal(&mut w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(StatsHeader {
      data_size: data_size as u16,
    })
  }
}

/// Header data of CanvasGrid.
/// <https://docs.pixquare.art/pixquare-file/binary-specs#header-16-bytes-6>
/// 16 bytes
#[derive(Debug)]
struct CanvasGridHeader {
  /// Backward compatibility. Must be `0xFFFFFFFF`.
  _compat: i32,
  data_size: u32,
}

impl CanvasGridHeader {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, input) = take(16usize).parse(input)?;

    let (_input, (_compat, data_size)) = (le_i32, le_u32).parse(input)?;

    Ok((rest, Self { _compat, data_size }))
  }
}

impl Marshal for CanvasGridHeader {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    self._compat.marshal(w)?;
    self.data_size.marshal(w)?;

    Ok(())
  }
}

/// Settings data of grid for canvas.
/// <https://docs.pixquare.art/pixquare-file/binary-specs#canvasgrid>
#[derive(Debug, Clone)]
pub struct CanvasGrid {
  pub size: Size,
  pub coordinate: Coordinate,
  pub first_color: ArgbColor,
  pub second_color: ArgbColor,
  remaining_data: Vec<u8>,
}

impl CanvasGrid {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (input, header) = CanvasGridHeader::parse(input)?;
    let (rest, input) = take(header.data_size as usize).parse(input)?;

    let (remaining_data, (size, coordinate, first_color, second_color)) =
      (size, coordinate, argb_color, argb_color).parse(input)?;

    Ok((
      rest,
      Self {
        size,
        coordinate,
        first_color,
        second_color,
        remaining_data: remaining_data.into(),
      },
    ))
  }
}

impl ModelMarshal for CanvasGrid {
  type Header = CanvasGridHeader;
  const HEADER_SIZE: usize = 16usize;

  fn write_data<W: CountingWrite>(&self, w: &mut W) -> PMResult<Self::Header> {
    self.size.marshal(w)?;
    self.coordinate.marshal(w)?;
    self.first_color.marshal(w)?;
    self.second_color.marshal(w)?;
    TypeN::new(&self.remaining_data).marshal(w)?;

    let data_size = w.written_bytes();
    Ok(CanvasGridHeader {
      _compat: i32::MAX,
      data_size: data_size as u32,
    })
  }
}

/// Header data of GuideLine.
/// 14 bytes
/// <https://docs.pixquare.art/pixquare-file/binary-specs#header-14-bytes>
#[derive(Debug)]
struct GuideLineHeader {
  _compat: u32,
  data_size: u16,
  guide_line_type: GuideLineType,
}

impl GuideLineHeader {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, input) = take(14usize).parse(input)?;

    let (_input, (_compat, data_size, guide_line_type)) =
      (le_u32, le_u16, map(le_u8, |b| b.into())).parse(input)?;

    Ok((
      rest,
      Self {
        _compat,
        data_size,
        guide_line_type,
      },
    ))
  }
}

impl Marshal for GuideLineHeader {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    self._compat.marshal(w)?;
    self.data_size.marshal(w)?;
    self.guide_line_type.marshal(w)?;

    Ok(())
  }
}

/// Content data of grid type for GuideLine.
#[derive(Debug, Clone, PartialEq)]
pub struct GuideLineGridContent {
  pub size: Size,
  pub color: ArgbColor,
  pub visible: bool,
  /// Show in preview.
  pub is_shown_in_preview: bool,
  pub coordinate: Coordinate,
  remaining_data: Vec<u8>,
}

impl<'a> GuideLineGridContent {
  fn parser(
    data_size: usize,
  ) -> impl Parser<&'a [u8], Output = Self, Error = ParseError<&'a [u8]>> + Clone {
    move |input| {
      let (rest, input) = take(data_size).parse(input)?;
      let (remaining_data, (size, color, visible, is_shown_in_preview, coordinate)) =
        (size, argb_color, bool, bool, coordinate).parse(input)?;

      Ok((
        rest,
        Self {
          size,
          color,
          visible,
          is_shown_in_preview,
          coordinate,
          remaining_data: remaining_data.into(),
        },
      ))
    }
  }
}

impl ModelMarshal for GuideLineGridContent {
  type Header = GuideLineHeader;
  const HEADER_SIZE: usize = 14usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    self.size.marshal(&mut w)?;
    self.color.marshal(&mut w)?;
    self.visible.marshal(&mut w)?;
    self.is_shown_in_preview.marshal(&mut w)?;
    self.coordinate.marshal(w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(GuideLineHeader {
      _compat: 0,
      data_size: data_size as u16,
      guide_line_type: GuideLineType::Grid,
    })
  }
}

/// Content data of isometric type for GuideLine.
#[derive(Debug, Clone, PartialEq)]
pub struct GuideLineIsometricContent {
  pub size: Size,
  pub color: ArgbColor,
  pub visible: bool,
  /// Whether to show in preview.
  pub is_shown_in_preview: bool,
  /// Whether to display the vertical line.
  /// This property is not listed in the official binary-spec.
  pub is_shown_vertical_line: bool,
  pub coordinate: Coordinate,
  remaining_data: Vec<u8>,
}

impl<'a> GuideLineIsometricContent {
  fn parser(
    data_size: usize,
  ) -> impl Parser<&'a [u8], Output = Self, Error = ParseError<&'a [u8]>> + Clone {
    move |input| {
      let (rest, input) = take(data_size).parse(input)?;
      let (
        remaining_data,
        (size, color, visible, is_shown_in_preview, is_shown_vertical_line, coordinate),
      ) = (size, argb_color, bool, bool, bool, coordinate).parse(input)?;

      Ok((
        rest,
        Self {
          size,
          color,
          visible,
          is_shown_in_preview,
          is_shown_vertical_line,
          coordinate,
          remaining_data: remaining_data.into(),
        },
      ))
    }
  }
}

impl ModelMarshal for GuideLineIsometricContent {
  type Header = GuideLineHeader;
  const HEADER_SIZE: usize = 14usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    self.size.marshal(&mut w)?;
    self.color.marshal(&mut w)?;
    self.visible.marshal(&mut w)?;
    self.is_shown_in_preview.marshal(&mut w)?;
    self.is_shown_vertical_line.marshal(&mut w)?;
    self.coordinate.marshal(w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(GuideLineHeader {
      _compat: 0,
      data_size: data_size as u16,
      guide_line_type: GuideLineType::Isometric,
    })
  }
}

/// Content data of perspective for GuideLine.
#[derive(Debug, Clone, PartialEq)]
pub struct GuideLinePerspectiveContent {
  /// An array of x-values of perspective point coordinates.
  pub x_coordinates: Vec<f32>,
  /// An array of y-values of perspective point coordinates.
  pub y_coordinates: Vec<f32>,
  /// An array of line counts for each point.
  pub line_counts: Vec<u32>,
  /// Colors of each point.
  pub colors: Vec<ArgbColor>,
  pub visible: bool,
  /// Show in preview.
  pub is_shown_in_preview: bool,
  remaining_data: Vec<u8>,
}

impl<'a> GuideLinePerspectiveContent {
  fn parser(
    data_size: usize,
  ) -> impl Parser<&'a [u8], Output = Self, Error = ParseError<&'a [u8]>> + Clone {
    move |input| {
      let (rest, input) = take(data_size).parse(input)?;
      let (
        remaining_data,
        (x_coordinates, y_coordinates, line_counts, colors, visible, is_shown_in_preview),
      ) = (
        array_type(le_f32),
        array_type(le_f32),
        array_type(le_u32),
        array_type(argb_color),
        bool,
        bool,
      )
        .parse(input)?;

      Ok((
        rest,
        Self {
          x_coordinates,
          y_coordinates,
          line_counts,
          colors,
          visible,
          is_shown_in_preview,
          remaining_data: remaining_data.into(),
        },
      ))
    }
  }
}

impl ModelMarshal for GuideLinePerspectiveContent {
  type Header = GuideLineHeader;
  const HEADER_SIZE: usize = 14usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    self.x_coordinates.marshal(&mut w)?;
    self.y_coordinates.marshal(&mut w)?;
    self.line_counts.marshal(&mut w)?;
    self.colors.marshal(&mut w)?;
    self.visible.marshal(&mut w)?;
    self.is_shown_in_preview.marshal(&mut w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(GuideLineHeader {
      _compat: 0,
      data_size: data_size as u16,
      guide_line_type: GuideLineType::Perspective,
    })
  }
}

/// Content data of unknown GuideLine.
#[derive(Debug, Clone, PartialEq)]
pub struct GuideLineUnknownContent {
  data_type_value: u8,
  remaining_data: Vec<u8>,
}

impl<'a> GuideLineUnknownContent {
  fn parser(
    data_size: usize,
    data_type_value: u8,
  ) -> impl Parser<&'a [u8], Output = Self, Error = ParseError<&'a [u8]>> + Clone {
    move |input: &'a [u8]| {
      let (rest, remaining_data) = take(data_size).parse(input)?;

      Ok((
        rest,
        Self {
          data_type_value,
          remaining_data: remaining_data.into(),
        },
      ))
    }
  }
}

impl ModelMarshal for GuideLineUnknownContent {
  type Header = GuideLineHeader;
  const HEADER_SIZE: usize = 14usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(GuideLineHeader {
      _compat: 0,
      data_size: data_size as u16,
      guide_line_type: GuideLineType::Unknown(self.data_type_value),
    })
  }
}

/// Settings data of GuideLine.
/// <https://docs.pixquare.art/pixquare-file/binary-specs#content-14>
#[derive(Debug, Clone, PartialEq)]
pub enum GuideLine {
  Grid(GuideLineGridContent),
  Isometric(GuideLineIsometricContent),
  Perspective(GuideLinePerspectiveContent),
  Unknown(GuideLineUnknownContent),
}

impl GuideLine {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (input, header) = GuideLineHeader::parse(input)?;

    match header.guide_line_type {
      GuideLineType::Grid => {
        let (input, content) =
          GuideLineGridContent::parser(header.data_size as usize).parse(input)?;

        Ok((input, Self::Grid(content)))
      }
      GuideLineType::Isometric => {
        let (input, content) =
          GuideLineIsometricContent::parser(header.data_size as usize).parse(input)?;

        Ok((input, Self::Isometric(content)))
      }
      GuideLineType::Perspective => {
        let (input, content) =
          GuideLinePerspectiveContent::parser(header.data_size as usize).parse(input)?;

        Ok((input, Self::Perspective(content)))
      }
      GuideLineType::Unknown(v) => {
        let (input, content) =
          GuideLineUnknownContent::parser(header.data_size as usize, v).parse(input)?;

        Ok((input, Self::Unknown(content)))
      }
    }
  }
}

impl Marshal for GuideLine {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    match self {
      GuideLine::Grid(content) => {
        content.marshal(w)?;

        Ok(())
      }
      GuideLine::Isometric(content) => {
        content.marshal(w)?;

        Ok(())
      }
      GuideLine::Perspective(content) => {
        content.marshal(w)?;

        Ok(())
      }
      GuideLine::Unknown(content) => {
        content.marshal(w)?;

        Ok(())
      }
    }
  }
}

/// Header data of Post-processor.
/// 16 bytes
/// <https://docs.pixquare.art/pixquare-file/binary-specs#header-16-bytes-6>
#[derive(Debug)]
struct PostProcessorHeader {
  /// Total size of this model.
  data_size: u16,
  processor_type: ProcessorType,
}

impl PostProcessorHeader {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, input) = take(16usize).parse(input)?;

    let (_input, (data_size, processor_type)) = (le_u16, map(le_u8, |b| b.into())).parse(input)?;

    Ok((
      rest,
      Self {
        data_size,
        processor_type,
      },
    ))
  }
}

impl Marshal for PostProcessorHeader {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    self.data_size.marshal(w)?;
    self.processor_type.marshal(w)?;

    Ok(())
  }
}

/// Content data of CRT for Post-processor.
#[derive(Debug, Clone)]
pub struct PostProcessorCrtContent {
  pub id: String,
  pub is_pixel_independent: bool,
  /// Scan line intensity (0-1).
  pub scan_line_intensity: f64,
  /// Glow intensity (0-1).
  pub glow_intensity: f64,
  pub enabled: bool,
  remaining_data: Vec<u8>,
}

impl<'a> PostProcessorCrtContent {
  fn parser(
    data_size: usize,
  ) -> impl Parser<&'a [u8], Output = Self, Error = ParseError<&'a [u8]>> + Clone {
    move |input| {
      let (rest, input) = take(data_size).parse(input)?;
      let (
        remaining_data,
        (id, is_pixel_independent, scan_line_intensity, glow_intensity, enabled),
      ) = (string, bool, le_f64, le_f64, bool).parse(input)?;

      Ok((
        rest,
        Self {
          id: id.to_string(),
          is_pixel_independent,
          scan_line_intensity,
          glow_intensity,
          enabled,
          remaining_data: remaining_data.into(),
        },
      ))
    }
  }
}

impl ModelMarshal for PostProcessorCrtContent {
  type Header = PostProcessorHeader;
  const HEADER_SIZE: usize = 16usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    let _ = self.id.marshal(&mut w)?;
    self.is_pixel_independent.marshal(&mut w)?;
    self.scan_line_intensity.marshal(&mut w)?;
    self.glow_intensity.marshal(&mut w)?;
    self.enabled.marshal(&mut w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(PostProcessorHeader {
      data_size: data_size as u16,
      processor_type: ProcessorType::Crt,
    })
  }
}

/// Content data of Vignette for Post-processor.
#[derive(Debug, Clone)]
pub struct PostProcessorVignetteContent {
  pub id: String,
  pub is_pixel_independent: bool,
  pub color: ArgbColor,
  /// Intensity (0-1).
  pub intensity: f64,
  pub enabled: bool,
  remaining_data: Vec<u8>,
}

impl<'a> PostProcessorVignetteContent {
  pub(crate) fn apply(
    &self,
    target: &mut [ArgbColor],
    canvas_size: &Size,
  ) -> Result<(), ArtworkOperationError> {
    if !self.enabled {
      return Ok(());
    }

    let mut overlay = vec![self.color; canvas_size.width as usize * canvas_size.height as usize];
    let width = canvas_size.width as usize;
    let height = canvas_size.height as usize;

    let center_x = (width - 1) as f64 / 2.;
    let center_y = (height - 1) as f64 / 2.;
    let max_d = ((width as f64).powi(2) + (height as f64).powi(2)).sqrt() / 2.;

    for y in 0..height {
      for x in 0..width {
        let d = ((x as f64 - center_x).powi(2) + (y as f64 - center_y).powi(2)).sqrt();
        let normalized_d = d / max_d;

        let value = smoothstep(normalized_d, 0.1, 1.3);
        let amount = value * self.intensity;

        let overlay_index = y * width + x;
        overlay[overlay_index].multiply_alpha_f32(amount as f32);
      }
    }

    batch_blend_with_in_place(
      &overlay,
      target,
      BlendMode::Normal.into(),
      PorterDuff::SourceAtop,
    )?;

    Ok(())
  }

  fn parser(
    data_size: usize,
  ) -> impl Parser<&'a [u8], Output = Self, Error = ParseError<&'a [u8]>> + Clone {
    move |input| {
      let (rest, input) = take(data_size).parse(input)?;
      let (remaining_data, (id, is_pixel_independent, color, intensity, enabled)) =
        (string, bool, argb_color, le_f64, bool).parse(input)?;

      Ok((
        rest,
        Self {
          id: id.to_string(),
          is_pixel_independent,
          color,
          intensity,
          enabled,
          remaining_data: remaining_data.into(),
        },
      ))
    }
  }
}

impl ModelMarshal for PostProcessorVignetteContent {
  type Header = PostProcessorHeader;
  const HEADER_SIZE: usize = 16usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    let _ = self.id.marshal(&mut w)?;
    self.is_pixel_independent.marshal(&mut w)?;
    self.color.marshal(&mut w)?;
    self.intensity.marshal(&mut w)?;
    self.enabled.marshal(&mut w)?;
    self.remaining_data.marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(PostProcessorHeader {
      data_size: data_size as u16,
      processor_type: ProcessorType::Vignette,
    })
  }
}

/// Content data of Bloom for Post-processor.
#[derive(Debug, Clone)]
pub struct PostProcessorBloomContent {
  pub id: String,
  pub is_pixel_independent: bool,
  /// Threshold (0-1).
  pub threshold: f64,
  /// Intensity (0-1).
  pub intensity: f64,
  /// Radius (0-1).
  pub radius: f64,
  pub enabled: bool,
  remaining_data: Vec<u8>,
}

impl<'a> PostProcessorBloomContent {
  pub(crate) fn apply(
    &self,
    target: &mut [ArgbColor],
    canvas_size: &Size,
  ) -> Result<(), ArtworkOperationError> {
    if !self.enabled {
      return Ok(());
    }

    let intensity = adjust_intensity(self.intensity);
    let threshold = adjust_threshold(self.threshold);
    let bloom_source = create_bloom_source(target, intensity);

    let min_dimension = canvas_size.width.min(canvas_size.height) as f64;
    let influence_radius = self.radius * min_dimension;
    let sigma = (influence_radius / 3_f64.sqrt()).max(0.55);
    let blurred_colors = apply_gaussian_blur(&bloom_source, canvas_size, sigma);

    let blurred = create_bloom_difference(&bloom_source, &blurred_colors, threshold);

    batch_blend_with_in_place(
      &blurred,
      target,
      BlendMode::ColorDodge.into(),
      PorterDuff::SourceAtop,
    )?;

    Ok(())
  }

  fn parser(
    data_size: usize,
  ) -> impl Parser<&'a [u8], Output = Self, Error = ParseError<&'a [u8]>> + Clone {
    move |input| {
      let (rest, input) = take(data_size).parse(input)?;
      let (remaining_data, (id, is_pixel_independent, threshold, intensity, radius, enabled)) =
        (string, bool, le_f64, le_f64, le_f64, bool).parse(input)?;

      Ok((
        rest,
        Self {
          id: id.to_string(),
          is_pixel_independent,
          threshold,
          intensity,
          radius,
          enabled,
          remaining_data: remaining_data.into(),
        },
      ))
    }
  }
}

impl ModelMarshal for PostProcessorBloomContent {
  type Header = PostProcessorHeader;
  const HEADER_SIZE: usize = 16usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    let _ = self.id.marshal(&mut w)?;
    self.is_pixel_independent.marshal(&mut w)?;
    self.threshold.marshal(&mut w)?;
    self.intensity.marshal(&mut w)?;
    self.radius.marshal(&mut w)?;
    self.enabled.marshal(&mut w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(PostProcessorHeader {
      data_size: data_size as u16,
      processor_type: ProcessorType::Bloom,
    })
  }
}

/// Content data of Round pixel for Post-processor.
#[derive(Debug, Clone)]
pub struct PostProcessorRoundPixelContent {
  pub id: String,
  pub is_contiguous: bool,
  pub background_color: ArgbColor,
  /// Intensity (0-1).
  pub intensity: f64,
  pub enabled: bool,
  remaining_data: Vec<u8>,
}

impl<'a> PostProcessorRoundPixelContent {
  fn parser(
    data_size: usize,
  ) -> impl Parser<&'a [u8], Output = Self, Error = ParseError<&'a [u8]>> + Clone {
    move |input| {
      let (rest, input) = take(data_size).parse(input)?;
      let (remaining_data, (id, is_contiguous, background_color, intensity, enabled)) =
        (string, bool, argb_color, le_f64, bool).parse(input)?;

      Ok((
        rest,
        Self {
          id: id.to_string(),
          is_contiguous,
          background_color,
          intensity,
          enabled,
          remaining_data: remaining_data.into(),
        },
      ))
    }
  }
}

impl ModelMarshal for PostProcessorRoundPixelContent {
  type Header = PostProcessorHeader;
  const HEADER_SIZE: usize = 16usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    let _ = self.id.marshal(&mut w)?;
    self.is_contiguous.marshal(&mut w)?;
    self.background_color.marshal(&mut w)?;
    self.intensity.marshal(&mut w)?;
    self.enabled.marshal(&mut w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(PostProcessorHeader {
      data_size: data_size as u16,
      processor_type: ProcessorType::RoundPixel,
    })
  }
}

/// Content data of unknown Post-processor.
#[derive(Debug, Clone)]
pub struct PostProcessorUnknownContent {
  data_type_value: u8,
  remaining_data: Vec<u8>,
}

impl<'a> PostProcessorUnknownContent {
  fn parser(
    data_size: usize,
    data_type_value: u8,
  ) -> impl Parser<&'a [u8], Output = Self, Error = ParseError<&'a [u8]>> + Clone {
    move |input: &'a [u8]| {
      let (rest, remaining_data) = take(data_size).parse(input)?;

      Ok((
        rest,
        Self {
          data_type_value,
          remaining_data: remaining_data.into(),
        },
      ))
    }
  }
}

impl ModelMarshal for PostProcessorUnknownContent {
  type Header = PostProcessorHeader;
  const HEADER_SIZE: usize = 16usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(PostProcessorHeader {
      data_size: data_size as u16,
      processor_type: ProcessorType::Unknown(self.data_type_value),
    })
  }
}

/// Settings data of Post-processor.
#[derive(Debug, Clone)]
pub enum PostProcessor {
  Crt(PostProcessorCrtContent),
  Vignette(PostProcessorVignetteContent),
  Bloom(PostProcessorBloomContent),
  RoundPixel(PostProcessorRoundPixelContent),
  Unknown(PostProcessorUnknownContent),
}

impl PostProcessor {
  pub(crate) fn apply(
    &self,
    target: &mut [ArgbColor],
    canvas_size: &Size,
  ) -> Result<(), ArtworkOperationError> {
    match self {
      Self::Crt(_) => Ok(()),
      Self::Vignette(content) => content.apply(target, canvas_size),
      Self::Bloom(content) => content.apply(target, canvas_size),
      Self::RoundPixel(_) => Ok(()),
      Self::Unknown(_) => Ok(()),
    }
  }

  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (input, header) = PostProcessorHeader::parse(input)?;

    match header.processor_type {
      ProcessorType::Crt => {
        let (input, content) =
          PostProcessorCrtContent::parser(header.data_size as usize).parse(input)?;

        Ok((input, Self::Crt(content)))
      }
      ProcessorType::Vignette => {
        let (input, content) =
          PostProcessorVignetteContent::parser(header.data_size as usize).parse(input)?;

        Ok((input, Self::Vignette(content)))
      }
      ProcessorType::Bloom => {
        let (input, content) =
          PostProcessorBloomContent::parser(header.data_size as usize).parse(input)?;

        Ok((input, Self::Bloom(content)))
      }
      ProcessorType::RoundPixel => {
        let (input, content) =
          PostProcessorRoundPixelContent::parser(header.data_size as usize).parse(input)?;

        Ok((input, Self::RoundPixel(content)))
      }
      ProcessorType::Unknown(v) => {
        let (input, content) =
          PostProcessorUnknownContent::parser(header.data_size as usize, v).parse(input)?;

        Ok((input, Self::Unknown(content)))
      }
    }
  }
}

impl Marshal for PostProcessor {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    match self {
      PostProcessor::Crt(content) => {
        content.marshal(w)?;
        Ok(())
      }
      PostProcessor::Vignette(content) => {
        content.marshal(w)?;
        Ok(())
      }
      PostProcessor::Bloom(content) => {
        content.marshal(w)?;
        Ok(())
      }
      PostProcessor::RoundPixel(content) => {
        content.marshal(w)?;
        Ok(())
      }
      PostProcessor::Unknown(content) => {
        content.marshal(w)?;
        Ok(())
      }
    }
  }
}

/// Header data of Modifier.
/// 16 bytes
/// <https://docs.pixquare.art/pixquare-file/binary-specs#header-16-bytes-7>
#[derive(Debug)]
struct ModifierHeader {
  data_size: u64,
  modifier_type: ModifierType,
}

impl ModifierHeader {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, input) = take(16usize).parse(input)?;

    let (_input, (data_size, modifier_type)) = (le_u64, map(le_u8, |b| b.into())).parse(input)?;

    Ok((
      rest,
      Self {
        data_size,
        modifier_type,
      },
    ))
  }
}

impl Marshal for ModifierHeader {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    self.data_size.marshal(w)?;
    self.modifier_type.marshal(w)?;

    Ok(())
  }
}

/// Content data of Animation speed multiplier for Modifier.
#[derive(Debug, Clone)]
pub struct ModifierAnimationSpeedMultiplierContent {
  id: String,
  enabled: bool,
  /// The multiplier.
  /// 2 means twice as fast, 0.5 means 2 times slower.
  multiplier: f32,
  remaining_data: Vec<u8>,
}

impl<'a> ModifierAnimationSpeedMultiplierContent {
  fn parser(
    data_size: usize,
  ) -> impl Parser<&'a [u8], Output = Self, Error = ParseError<&'a [u8]>> + Clone {
    move |input| {
      let (rest, input) = take(data_size).parse(input)?;
      let (remaining_data, (id, enabled, multiplier)) = (string, bool, le_f32).parse(input)?;

      Ok((
        rest,
        Self {
          id: id.to_string(),
          enabled,
          multiplier,
          remaining_data: remaining_data.into(),
        },
      ))
    }
  }
}

impl ModelMarshal for ModifierAnimationSpeedMultiplierContent {
  type Header = ModifierHeader;
  const HEADER_SIZE: usize = 16usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    let _ = self.id.marshal(&mut w)?;
    self.enabled.marshal(&mut w)?;
    self.multiplier.marshal(&mut w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(ModifierHeader {
      data_size: data_size as u64,
      modifier_type: ModifierType::AnimationSpeedMultiplier,
    })
  }
}

/// Content data of Animation speed multiplier for Modifier.
#[derive(Debug, Clone)]
pub struct ModifierUnknownContent {
  data_type_value: u8,
  remaining_data: Vec<u8>,
}

impl<'a> ModifierUnknownContent {
  fn parser(
    data_size: usize,
    data_type_value: u8,
  ) -> impl Parser<&'a [u8], Output = Self, Error = ParseError<&'a [u8]>> + Clone {
    move |input: &'a [u8]| {
      let (rest, remaining_data) = take(data_size).parse(input)?;

      Ok((
        rest,
        Self {
          data_type_value,
          remaining_data: remaining_data.into(),
        },
      ))
    }
  }
}

impl ModelMarshal for ModifierUnknownContent {
  type Header = ModifierHeader;
  const HEADER_SIZE: usize = 16usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(ModifierHeader {
      data_size: data_size as u64,
      modifier_type: ModifierType::Unknown(self.data_type_value),
    })
  }
}

/// <https://docs.pixquare.art/pixquare-file/binary-specs#content-16>
#[derive(Debug, Clone)]
pub enum Modifier {
  AnimationSpeedMultiplier(ModifierAnimationSpeedMultiplierContent),
  Unknown(ModifierUnknownContent),
}

impl Modifier {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (input, header) = ModifierHeader::parse(input)?;

    match header.modifier_type {
      ModifierType::AnimationSpeedMultiplier => {
        let (input, content) =
          ModifierAnimationSpeedMultiplierContent::parser(header.data_size as usize)
            .parse(input)?;

        Ok((input, Self::AnimationSpeedMultiplier(content)))
      }
      ModifierType::Unknown(v) => {
        let (input, content) =
          ModifierUnknownContent::parser(header.data_size as usize, v).parse(input)?;

        Ok((input, Self::Unknown(content)))
      }
    }
  }
}

impl Marshal for Modifier {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    match self {
      Modifier::AnimationSpeedMultiplier(content) => {
        content.marshal(w)?;

        Ok(())
      }
      Modifier::Unknown(content) => {
        content.marshal(w)?;

        Ok(())
      }
    }
  }
}

/// Header data of PaletteOrganization.
/// 16 bytes
/// <https://docs.pixquare.art/pixquare-file/binary-specs#header-16-bytes-8>
#[derive(Debug)]
struct PaletteOrganizationHeader {
  /// Total size of this model.
  data_size: u16,
  organization_type: PaletteOrganizationType,
}

impl PaletteOrganizationHeader {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, input) = take(16usize).parse(input)?;

    let (_input, (data_size, organization_type)) =
      (le_u16, map(le_u8, |b| b.into())).parse(input)?;

    Ok((
      rest,
      Self {
        data_size,
        organization_type,
      },
    ))
  }
}

impl Marshal for PaletteOrganizationHeader {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    self.data_size.marshal(w)?;
    self.organization_type.marshal(w)?;

    Ok(())
  }
}

/// Content data of Packed for PaletteOrganization.
#[derive(Debug, Clone, PartialEq)]
struct PaletteOrganizationPackedContent;

impl ModelMarshal for PaletteOrganizationPackedContent {
  type Header = PaletteOrganizationHeader;
  const HEADER_SIZE: usize = 16usize;

  fn write_data<W: CountingWrite>(&self, w: &mut W) -> PMResult<Self::Header> {
    let data_size = w.written_bytes();
    Ok(PaletteOrganizationHeader {
      data_size: data_size as u16,
      organization_type: PaletteOrganizationType::Packed,
    })
  }
}

/// Content data of Anywhere for PaletteOrganization.
#[derive(Debug, Clone, PartialEq)]
pub struct PaletteOrganizationAnywhereContent {
  pub size: Size,
  /// The arrangement that fits into the size above.
  /// true - empty space
  /// false - color space
  pub arrangements: Vec<bool>,
  remaining_data: Vec<u8>,
}

impl<'a> PaletteOrganizationAnywhereContent {
  fn parser(
    data_size: usize,
  ) -> impl Parser<&'a [u8], Output = Self, Error = ParseError<&'a [u8]>> + Clone {
    move |input| {
      let (rest, input) = take(data_size).parse(input)?;
      let (input, size) = size.parse(input)?;
      let (remaining_data, arrangements) =
        type_n(bool, (size.width as usize) * (size.height as usize)).parse(input)?;

      Ok((
        rest,
        Self {
          size,
          arrangements,
          remaining_data: remaining_data.into(),
        },
      ))
    }
  }
}

impl ModelMarshal for PaletteOrganizationAnywhereContent {
  type Header = PaletteOrganizationHeader;
  const HEADER_SIZE: usize = 16usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    self.size.marshal(&mut w)?;
    TypeN::new(&self.arrangements).marshal(&mut w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(PaletteOrganizationHeader {
      data_size: data_size as u16,
      organization_type: PaletteOrganizationType::Anywhere,
    })
  }
}

/// Content data of unknown PaletteOrganization.
#[derive(Debug, Clone, PartialEq)]
pub struct PaletteOrganizationUnknownContent {
  data_type_value: u8,
  remaining_data: Vec<u8>,
}

impl<'a> PaletteOrganizationUnknownContent {
  fn parser(
    data_size: usize,
    data_type_value: u8,
  ) -> impl Parser<&'a [u8], Output = Self, Error = ParseError<&'a [u8]>> + Clone {
    move |input: &'a [u8]| {
      let (rest, remaining_data) = take(data_size).parse(input)?;

      Ok((
        rest,
        Self {
          data_type_value,
          remaining_data: remaining_data.into(),
        },
      ))
    }
  }
}

impl ModelMarshal for PaletteOrganizationUnknownContent {
  type Header = PaletteOrganizationHeader;
  const HEADER_SIZE: usize = 16usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let data_size = w.written_bytes();
    Ok(PaletteOrganizationHeader {
      data_size: data_size as u16,
      organization_type: PaletteOrganizationType::Unknown(self.data_type_value),
    })
  }
}

/// <https://docs.pixquare.art/pixquare-file/binary-specs#content-17>
#[derive(Debug, Clone, PartialEq)]
pub enum PaletteOrganization {
  Packed,
  Anywhere(PaletteOrganizationAnywhereContent),
  Unknown(PaletteOrganizationUnknownContent),
}

impl PaletteOrganization {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (input, header) = PaletteOrganizationHeader::parse(input)?;

    match header.organization_type {
      PaletteOrganizationType::Packed => Ok((input, Self::Packed)),
      PaletteOrganizationType::Anywhere => {
        let (input, content) =
          PaletteOrganizationAnywhereContent::parser(header.data_size as usize).parse(input)?;

        Ok((input, Self::Anywhere(content)))
      }
      PaletteOrganizationType::Unknown(v) => {
        let (input, content) =
          PaletteOrganizationUnknownContent::parser(header.data_size as usize, v).parse(input)?;

        Ok((input, Self::Unknown(content)))
      }
    }
  }
}

impl Marshal for PaletteOrganization {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    match self {
      PaletteOrganization::Packed => {
        PaletteOrganizationPackedContent.marshal(w)?;

        Ok(())
      }
      PaletteOrganization::Anywhere(content) => {
        content.marshal(w)?;

        Ok(())
      }
      PaletteOrganization::Unknown(content) => {
        content.marshal(w)?;

        Ok(())
      }
    }
  }
}

/// Header data of Artwork.
/// <https://docs.pixquare.art/pixquare-file/binary-specs#header-64-bytes>
#[derive(Debug)]
struct ArtworkHeader {
  /// Total size of the file.
  pub file_size: u64,
  /// Length of `id`.
  pub id_len: u8,
  /// Backward compatibility. Always 2.
  _compat: u16,
}

impl ArtworkHeader {
  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (rest, input) = take(64usize).parse(input)?;
    let (input, file_size) = le_u64(input)?;
    let (input, id_len) = le_u8(input)?;
    let (_input, compat) = le_u16(input)?;

    Ok((
      rest,
      Self {
        file_size,
        id_len,
        _compat: compat,
      },
    ))
  }
}

impl Marshal for ArtworkHeader {
  fn marshal<W: Write>(&self, w: &mut W) -> PMResult<()> {
    self.file_size.marshal(w)?;
    self.id_len.marshal(w)?;
    self._compat.marshal(w)?;

    Ok(())
  }
}

/// This is the data of .px files.
/// <https://docs.pixquare.art/pixquare-file/binary-specs#content-18>
#[derive(Debug, Clone)]
pub struct Artwork {
  /// ID.
  pub id: String,
  /// Canvas size.
  pub canvas_size: Size,
  /// Entries at the root level of the artwork.
  /// Sorted in the actual order.
  /// A higher index means being above.
  pub entries: Vec<Entry>,
  pub groups: Vec<Group>,
  pub layers: Vec<Layer>,
  pub frame_contents: Vec<FrameContent>,
  pub palette: Vec<ArgbColor>,
  /// Default: []
  pub reference_layers: Vec<ReferenceLayer>,
  /// Default: []
  pub reference_images: Vec<Vec<u8>>,
  /// Default: []
  pub symmetry_lines: Vec<SymmetryLine>,
  /// Default: []
  pub tags: Vec<Tag>,
  /// Default: []
  pub tilesets: Vec<Tileset>,
  /// Default: []
  pub tilemap_layers: Vec<TilemapLayer>,
  /// Default: []
  pub tilemap_frame_contents: Vec<TilemapFrameContent>,
  /// Default: RGB
  pub color_depth: ColorDepth,
  /// Some stats of this file.
  pub stats: Stats,
  /// Ignore this byte.
  _unused: u8,
  /// Canvas grid config.
  /// Default: 16 x 16 Grid with blue color.
  pub canvas_grid: CanvasGrid,
  /// Guide line config.
  /// Default: 16 x 16 Grid with blue color.
  pub guide_line: GuideLine,
  /// Default: []
  pub post_processors: Vec<PostProcessor>,
  /// Default: Packed
  pub palette_organization: PaletteOrganization,
  /// Should record timelapse.
  pub is_need_timelapse: bool,
  /// Default: 0
  pub tiled_corners: Corners,
  /// Default: []
  pub modifiers: Vec<Modifier>,
  /// Default: (1, 1)
  pub pixel_size: Size,
  /// Default: []
  pub magic_layers: Vec<MagicLayer>,
  remaining_data: Vec<u8>,
}

impl<'a> Artwork {
  pub fn read(buf: &'a [u8]) -> Result<Self, ParseError<&'a [u8]>> {
    let (_rest, mut artwork) = Self::parse(buf).map_err(|nom_err| match nom_err {
      nom::Err::Error(e) | nom::Err::Failure(e) => e,
      nom::Err::Incomplete(_) => ParseError::Nom(buf, ErrorKind::Eof),
    })?;

    artwork
      .refresh_images()
      .map_err(|_e| ParseError::InvalidColorData)?;

    Ok(artwork)
  }

  /// Writes the file in Pixquare artwork binary format to any writer.
  pub fn write<W: Write>(&self, w: &mut W) -> Result<(), MarshalError> {
    self.marshal(w)?;

    Ok(())
  }

  /// Returns the image data for a specific frame.
  pub fn get_frame_image(
    &self,
    frame_index: usize,
    visibility: LayerVisibility,
  ) -> Result<Vec<u8>, ArtworkOperationError> {
    let composited_image = self.get_frame_image_inner(frame_index, visibility)?;

    let data_size = composited_image.len() * 4;
    let mut buf: Vec<u8> = vec![0b0; data_size];
    for (i, color) in composited_image.iter().enumerate() {
      buf[i * 4] = color.r;
      buf[i * 4 + 1] = color.g;
      buf[i * 4 + 2] = color.b;
      buf[i * 4 + 3] = color.a;
    }

    Ok(buf)
  }

  /// Returns the image data for a specific frame as straight-alpha.
  pub fn get_frame_image_as_straight_alpha(
    &self,
    frame_index: usize,
    visibility: LayerVisibility,
  ) -> Result<Vec<u8>, ArtworkOperationError> {
    let composited_image = self.get_frame_image_inner(frame_index, visibility)?;

    let data_size = composited_image.len() * 4;
    let mut buf: Vec<u8> = vec![0b0; data_size];
    for (i, color) in composited_image.iter().enumerate() {
      let color = color.to_straight_alpha();
      buf[i * 4] = color.r;
      buf[i * 4 + 1] = color.g;
      buf[i * 4 + 2] = color.b;
      buf[i * 4 + 3] = color.a;
    }

    Ok(buf)
  }

  pub fn get_frames(&self) -> &[Frame] {
    self
      .layers
      .first()
      .map(|layer| layer.frames.as_slice())
      .or_else(|| {
        self
          .magic_layers
          .first()
          .map(|layer| layer.frames.as_slice())
      })
      .or_else(|| {
        self
          .tilemap_layers
          .first()
          .map(|layer| layer.frames.as_slice())
      })
      .unwrap_or(&[])
  }

  pub fn get_frame(&self, index: usize) -> Option<&Frame> {
    self.get_frames().get(index)
  }

  pub fn frames_len(&self) -> usize {
    let layer_frames_len = self.layers.first().map_or(0, |l| l.frames.len());
    let tilemap_layer_frames_len = self.tilemap_layers.first().map_or(0, |l| l.frames.len());
    let magic_layer_frames_len = self.magic_layers.first().map_or(0, |l| l.frames.len());

    layer_frames_len
      .max(tilemap_layer_frames_len)
      .max(magic_layer_frames_len)
  }

  /// Returns size of the rendering image, accounting for pixel size and other factors.
  pub fn render_size(&self) -> Size {
    self.canvas_size * self.pixel_size
  }

  /// Refresh artwork images by current binary data.
  /// This method must be called whenever the binary data of a FrameContent or Tileset image is updated.
  pub fn refresh_images(&mut self) -> Result<(), ArtworkOperationError> {
    for frame_content in &mut self.frame_contents {
      frame_content.refresh_image(self.color_depth, &self.palette)?;
    }

    for tileset in &mut self.tilesets {
      tileset.refresh_tile_images(self.color_depth, &self.palette)?;
    }

    Ok(())
  }

  fn parse(input: &[u8]) -> PPResult<&[u8], Self> {
    let (input, header) = ArtworkHeader::parse(input)?;

    let (
      remaining_data,
      (
        id,
        canvas_size,
        (
          entries,
          groups,
          layers,
          frame_contents,
          palette,
          reference_layers,
          reference_images,
          symmetry_lines,
          tags,
          tilesets,
          tilemap_layers,
          tilemap_frame_contents,
        ),
        color_depth,
        stats,
        _unused,
        canvas_grid,
        guide_line,
        post_processors,
        palette_organization,
        is_need_timelapse,
        tiled_corners,
        modifiers,
        pixel_size,
        magic_layers,
      ),
    ) = (
      dumb_string(header.id_len as usize),
      size,
      (
        array_type(Entry::parse),
        array_type(Group::parse),
        array_type(Layer::parse),
        array_type(FrameContent::parse),
        array_type(argb_color),
        array_type(ReferenceLayer::parse),
        array_type(array_type(le_u8)),
        array_type(SymmetryLine::parse),
        array_type(Tag::parse),
        array_type(Tileset::parse),
        array_type(TilemapLayer::parse),
        array_type(TilemapFrameContent::parse),
      ),
      map(le_u8, |b| b.into()),
      Stats::parse,
      le_u8,
      CanvasGrid::parse,
      GuideLine::parse,
      array_type(PostProcessor::parse),
      PaletteOrganization::parse,
      bool,
      corners,
      array_type(Modifier::parse),
      size,
      array_type(MagicLayer::parse),
    )
      .parse(input)?;

    Ok((
      remaining_data,
      Self {
        id: id.to_string(),
        canvas_size,
        entries,
        groups,
        layers,
        frame_contents,
        palette,
        reference_layers,
        reference_images,
        symmetry_lines,
        tags,
        tilesets,
        tilemap_layers,
        tilemap_frame_contents,
        color_depth,
        stats,
        _unused,
        canvas_grid,
        guide_line,
        post_processors,
        palette_organization,
        is_need_timelapse,
        tiled_corners,
        modifiers,
        pixel_size,
        magic_layers,
        remaining_data: remaining_data.into(),
      },
    ))
  }

  fn get_frame_image_inner(
    &self,
    frame_index: usize,
    visibility: LayerVisibility,
  ) -> Result<Vec<ArgbColor>, ArtworkOperationError> {
    let render_plan = RenderPlan::build(self, frame_index, visibility)?;

    let pixel_len = (self.canvas_size.width as usize) * (self.canvas_size.height as usize);
    let mut composited_image = vec![ArgbColor::TRANSPARENT; pixel_len];

    render_plan.render_onto(&mut composited_image)?;

    composited_image = self.scale_image(&composited_image);

    for ps in &self.post_processors {
      ps.apply(&mut composited_image, &self.render_size())?;
    }

    Ok(composited_image)
  }

  fn scale_image(&self, image: &[ArgbColor]) -> Vec<ArgbColor> {
    let scaled_width = self.canvas_size.width as usize * self.pixel_size.width as usize;
    let mut scaled_image =
      vec![
        ArgbColor::TRANSPARENT;
        image.len() * self.pixel_size.width as usize * self.pixel_size.height as usize
      ];

    for (original_index, pixel) in image.iter().enumerate() {
      let original_x = original_index % self.canvas_size.width as usize;
      let original_y = original_index / self.canvas_size.width as usize;

      for offset_x in 0..self.pixel_size.width as usize {
        let scaled_x = original_x * self.pixel_size.width as usize + offset_x;

        for offset_y in 0..self.pixel_size.height as usize {
          let scaled_y = original_y * self.pixel_size.height as usize + offset_y;
          let scaled_index = scaled_y * scaled_width + scaled_x;

          scaled_image[scaled_index] = *pixel;
        }
      }
    }

    scaled_image
  }
}

impl ModelMarshal for Artwork {
  type Header = ArtworkHeader;
  const HEADER_SIZE: usize = 64usize;

  fn write_data<W: CountingWrite>(&self, mut w: &mut W) -> PMResult<Self::Header> {
    let id_len = self.id.len();

    DumbString::new(self.id.clone()).marshal(&mut w)?;
    self.canvas_size.marshal(&mut w)?;
    self.entries.marshal(&mut w)?;
    self.groups.marshal(&mut w)?;
    self.layers.marshal(&mut w)?;
    self.frame_contents.marshal(&mut w)?;
    self.palette.marshal(&mut w)?;
    self.reference_layers.marshal(&mut w)?;
    self.reference_images.marshal(&mut w)?;
    self.symmetry_lines.marshal(&mut w)?;
    self.tags.marshal(&mut w)?;
    self.tilesets.marshal(&mut w)?;
    self.tilemap_layers.marshal(&mut w)?;
    self.tilemap_frame_contents.marshal(&mut w)?;
    self.color_depth.marshal(&mut w)?;
    self.stats.marshal(&mut w)?;
    self._unused.marshal(&mut w)?;
    self.canvas_grid.marshal(&mut w)?;
    self.guide_line.marshal(&mut w)?;
    self.post_processors.marshal(&mut w)?;
    self.palette_organization.marshal(&mut w)?;
    self.is_need_timelapse.marshal(&mut w)?;
    self.tiled_corners.marshal(&mut w)?;
    self.modifiers.marshal(&mut w)?;
    self.pixel_size.marshal(&mut w)?;
    self.magic_layers.marshal(w)?;
    TypeN::new(&self.remaining_data).marshal(&mut w)?;

    let file_size = w.written_bytes();
    Ok(ArtworkHeader {
      file_size: file_size as u64,
      id_len: id_len as u8,
      _compat: 2,
    })
  }
}

#[cfg(test)]
mod tests {
  use std::f32::consts::PI;

  use crate::composite_type::Coordinate;

  use super::*;

  #[test]
  fn test_read_file_data() {
    let path = "assets/fixtures/simple.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert_eq!(
      artwork.canvas_size,
      Size {
        width: 63,
        height: 63
      }
    );
    assert!(artwork.groups.is_empty());
    assert_eq!(artwork.layers[0].name, "base");
    assert_eq!(artwork.layers[1].name, "Layer 1");
    assert!(artwork.reference_layers.is_empty());
    assert!(artwork.reference_images.is_empty());
    assert!(artwork.symmetry_lines.is_empty());
    assert!(artwork.tags.is_empty());
    assert!(artwork.tilesets.is_empty());
    assert!(artwork.tilemap_layers.is_empty());
    assert!(artwork.tilemap_frame_contents.is_empty());
    assert_eq!(artwork.color_depth, ColorDepth::Rgb);
    assert_eq!(artwork.stats.spent, 513);
    assert_eq!(artwork.stats.stroke_count, 83);
    assert_eq!(artwork.stats.undos_count, 23);
    assert_eq!(artwork.stats.redos_count, 2);
    assert_eq!(artwork._unused, 0);
    assert_eq!(
      artwork.canvas_grid.size,
      Size {
        width: 16,
        height: 16,
      }
    );
    assert_eq!(
      artwork.canvas_grid.first_color,
      ArgbColor {
        r: 204,
        g: 204,
        b: 204,
        a: 255,
      }
    );
    assert_eq!(
      artwork.canvas_grid.second_color,
      ArgbColor {
        r: 230,
        g: 230,
        b: 230,
        a: 255,
      }
    );
    assert_eq!(
      artwork.guide_line,
      GuideLine::Grid(GuideLineGridContent {
        size: Size {
          width: 16,
          height: 16
        },
        color: ArgbColor {
          r: 0,
          g: 0,
          b: 255,
          a: 255
        },
        visible: false,
        is_shown_in_preview: false,
        coordinate: Coordinate { x: 0, y: 0 },
        remaining_data: vec![],
      })
    );
    assert!(artwork.post_processors.is_empty());
    assert_eq!(artwork.palette_organization, PaletteOrganization::Packed);
    assert!(!artwork.is_need_timelapse);
    assert_eq!(
      artwork.tiled_corners,
      Corners {
        top_left: false,
        top: false,
        top_right: false,
        right: false,
        bottom_right: false,
        bottom: false,
        bottom_left: false,
        left: false,
      }
    );
    assert!(artwork.modifiers.is_empty());
    assert_eq!(artwork.pixel_size, Size::new(1, 1));

    // NOTE: There is currently binary data whose purpose cannot be determined from the binary specification.
    // assert!(artwork.remaining_data.is_empty());

    if !artwork.remaining_data.is_empty() {
      eprintln!(
        "Warning: Unrecognized artwork data: {:02X?}",
        artwork.remaining_data,
      );
    }
  }

  #[test]
  fn test_parse_entry_data() {
    let path = "assets/fixtures/entry.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert_eq!(artwork.entries.len(), 5);
    assert!(
      artwork
        .layers
        .iter()
        .any(|l| l.id == artwork.entries[0].id && l.name == "Layer 1")
    );
    assert!(
      artwork
        .layers
        .iter()
        .any(|l| l.id == artwork.entries[1].id && l.name == "Layer 2")
    );
    assert!(
      artwork
        .groups
        .iter()
        .any(|g| g.id == artwork.entries[2].id && g.name == "Group 1")
    );
    assert_eq!(artwork.entries[3].id, artwork.reference_layers[0].id);
    assert_eq!(artwork.entries[4].id, artwork.tilemap_layers[0].id);

    // check for unspecified data in binary-spec.
    assert!(artwork.entries[0].remaining_data.is_empty());
  }

  #[test]
  fn test_parse_group_data() {
    let path = "assets/fixtures/group.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert_eq!(artwork.groups.len(), 3);
    // Group 1
    assert_eq!(artwork.groups[0].name, "Group 1");
    assert_eq!(artwork.groups[0].child_entries.len(), 3);
    assert_eq!(artwork.groups[0].opacity, f16::from_f32(1.0));
    assert!(artwork.groups[0].visible);
    assert!(!artwork.groups[0].content_locked);
    assert!(artwork.groups[0].selected);
    assert!(artwork.groups[0].alpha_locked);
    assert!(!artwork.groups[0].expanded);
    assert!(artwork.groups[0].cropping_masks.is_empty());
    assert_eq!(artwork.groups[0].clipping_masks.len(), 1);
    assert_eq!(artwork.groups[0].color, ArgbColor::default());
    // Group2
    assert_eq!(artwork.groups[1].name, "Group 2");
    assert_eq!(artwork.groups[1].child_entries.len(), 1);
    assert_eq!(artwork.groups[1].opacity, f16::from_f32(1.0));
    assert!(!artwork.groups[1].visible);
    assert!(artwork.groups[1].content_locked);
    assert!(!artwork.groups[1].selected);
    assert!(!artwork.groups[1].alpha_locked);
    assert!(artwork.groups[1].expanded);
    assert!(artwork.groups[1].cropping_masks.is_empty());
    assert!(artwork.groups[1].clipping_masks.is_empty());
    assert_eq!(artwork.groups[1].color, ArgbColor::default());
    // Group 3
    assert_eq!(artwork.groups[2].name, "Group 3");
    assert_eq!(artwork.groups[2].child_entries.len(), 1);
    assert_eq!(artwork.groups[2].opacity, f16::from_f32(0.77));
    assert!(artwork.groups[2].visible);
    assert!(!artwork.groups[2].content_locked);
    assert!(!artwork.groups[2].selected);
    assert!(!artwork.groups[2].alpha_locked);
    assert!(artwork.groups[2].expanded);
    assert!(artwork.groups[2].cropping_masks.is_empty());
    assert!(artwork.groups[2].clipping_masks.is_empty());
    assert_eq!(artwork.groups[2].color, ArgbColor::new(143, 42, 42, 225));

    // check for unspecified data in binary-spec.
    assert!(artwork.groups[0].remaining_data.is_empty());
  }

  #[test]
  fn test_parse_layer_data() {
    let path = "assets/fixtures/layer.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert_eq!(artwork.layers.len(), 7);
    // Layer 1
    assert_eq!(artwork.layers[0].name, "Layer 1");
    assert_eq!(artwork.layers[0].frames.len(), 1);
    assert_eq!(artwork.layers[0].opacity, f16::from_f32(1.0));
    assert!(artwork.layers[0].visible);
    assert!(!artwork.layers[0].locked);
    assert!(!artwork.layers[0].selected);
    assert!(!artwork.layers[0].alpha_locked);
    assert_eq!(artwork.layers[0].blend_mode, BlendMode::Normal);
    assert!(!artwork.layers[0].linked);
    assert!(artwork.layers[0].cropping_masks.is_empty());
    assert!(artwork.layers[0].clipping_masks.is_empty());
    assert_eq!(artwork.layers[0].color, ArgbColor::new(98, 122, 93, 255));
    assert!(artwork.layers[0].fxs.is_empty());
    // Layer 2
    assert_eq!(artwork.layers[1].name, "Layer 2");
    assert_eq!(artwork.layers[1].frames.len(), 1);
    assert_eq!(artwork.layers[1].opacity, f16::from_f32(1.0));
    assert!(artwork.layers[1].visible);
    assert!(artwork.layers[1].locked);
    assert!(!artwork.layers[1].selected);
    assert!(!artwork.layers[1].alpha_locked);
    assert_eq!(artwork.layers[1].blend_mode, BlendMode::Normal);
    assert!(artwork.layers[1].linked);
    assert!(artwork.layers[1].cropping_masks.is_empty());
    assert!(artwork.layers[1].clipping_masks.is_empty());
    assert_eq!(artwork.layers[1].color, ArgbColor::default());
    assert!(artwork.layers[1].fxs.is_empty());
    // Layer 3
    assert_eq!(artwork.layers[2].name, "Layer 3");
    assert_eq!(artwork.layers[2].frames.len(), 1);
    assert_eq!(artwork.layers[2].opacity, f16::from_f32(1.0));
    assert!(!artwork.layers[2].visible);
    assert!(!artwork.layers[2].locked);
    assert!(!artwork.layers[2].selected);
    assert!(!artwork.layers[2].alpha_locked);
    assert_eq!(artwork.layers[2].blend_mode, BlendMode::Normal);
    assert!(!artwork.layers[2].linked);
    assert!(artwork.layers[2].cropping_masks.is_empty());
    assert!(artwork.layers[2].clipping_masks.is_empty());
    assert_eq!(artwork.layers[2].color, ArgbColor::default());
    assert!(artwork.layers[2].fxs.is_empty());
    // Layer 4
    assert_eq!(artwork.layers[3].name, "Layer 4");
    assert_eq!(artwork.layers[3].frames.len(), 1);
    assert_eq!(artwork.layers[3].opacity, f16::from_f32(0.58));
    assert!(artwork.layers[3].visible);
    assert!(!artwork.layers[3].locked);
    assert!(artwork.layers[3].selected);
    assert!(artwork.layers[3].alpha_locked);
    assert_eq!(artwork.layers[3].blend_mode, BlendMode::Normal);
    assert!(!artwork.layers[3].linked);
    assert!(artwork.layers[3].cropping_masks.is_empty());
    assert_eq!(artwork.layers[3].clipping_masks.len(), 1);
    assert_eq!(artwork.layers[3].color, ArgbColor::default());
    assert!(artwork.layers[3].fxs.is_empty());
    // Layer 5
    assert_eq!(artwork.layers[4].name, "Layer 5");
    assert_eq!(artwork.layers[4].frames.len(), 1);
    assert_eq!(artwork.layers[4].opacity, f16::from_f32(1.0));
    assert!(artwork.layers[4].visible);
    assert!(!artwork.layers[4].locked);
    assert!(!artwork.layers[4].selected);
    assert!(!artwork.layers[4].alpha_locked);
    assert_eq!(artwork.layers[4].blend_mode, BlendMode::Normal);
    assert!(!artwork.layers[4].linked);
    assert!(artwork.layers[4].cropping_masks.is_empty());
    assert!(artwork.layers[4].clipping_masks.is_empty());
    assert_eq!(artwork.layers[4].color, ArgbColor::default());
    assert!(artwork.layers[4].fxs.is_empty());
    // Layer 6
    assert_eq!(artwork.layers[5].name, "Layer 6");
    assert_eq!(artwork.layers[5].frames.len(), 1);
    assert_eq!(artwork.layers[5].opacity, f16::from_f32(1.0));
    assert!(artwork.layers[5].visible);
    assert!(!artwork.layers[5].locked);
    assert!(!artwork.layers[5].selected);
    assert!(!artwork.layers[5].alpha_locked);
    assert_eq!(artwork.layers[5].blend_mode, BlendMode::Overlay);
    assert!(!artwork.layers[5].linked);
    assert_eq!(artwork.layers[5].cropping_masks.len(), 1);
    assert!(artwork.layers[5].clipping_masks.is_empty());
    assert_eq!(artwork.layers[5].color, ArgbColor::default());
    assert!(artwork.layers[5].fxs.is_empty());
    // Layer 7
    assert_eq!(artwork.layers[6].name, "Layer 7");
    assert_eq!(artwork.layers[6].frames.len(), 1);
    assert_eq!(artwork.layers[6].opacity, f16::from_f32(1.0));
    assert!(artwork.layers[6].visible);
    assert!(!artwork.layers[6].locked);
    assert!(!artwork.layers[6].selected);
    assert!(!artwork.layers[6].alpha_locked);
    assert_eq!(artwork.layers[6].blend_mode, BlendMode::Normal);
    assert!(!artwork.layers[6].linked);
    assert!(artwork.layers[6].cropping_masks.is_empty());
    assert!(artwork.layers[6].clipping_masks.is_empty());
    assert_eq!(artwork.layers[6].color, ArgbColor::default());
    assert!(artwork.layers[6].fxs.is_empty());

    // check for unspecified data in binary-spec.
    assert!(artwork.layers[0].remaining_data.is_empty());
  }

  #[test]
  fn test_parse_layer_fx_data() {
    let path = "assets/fixtures/layer-fx.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert_eq!(artwork.layers.len(), 3);
    assert_eq!(artwork.layers[0].name, "Layer 1");
    assert_eq!(artwork.layers[0].fxs.len(), 1);
    let Fx::PatternOverlay(fx) = &artwork.layers[0].fxs[0] else {
      panic!("expected Fx::PatternOverlay");
    };
    assert!(fx.enabled);
    assert_eq!(
      fx.patterns.len(),
      (fx.pattern_size.width * fx.pattern_size.height) as usize
    );
    assert_eq!(fx.pattern_size, Size::new(8, 8));
    assert_eq!(fx.opacity, 0.8);
    assert_eq!(fx.blend_mode, BlendMode::Overlay);
    // check for unspecified data in binary-spec.
    assert!(fx.remaining_data.is_empty());

    assert_eq!(artwork.layers[1].name, "Layer 2");
    assert_eq!(artwork.layers[1].fxs.len(), 1);
    let Fx::ColorOverlay(fx) = &artwork.layers[1].fxs[0] else {
      panic!(
        "expected Fx::ColorOverlay, actual {:?}",
        &artwork.layers[1].fxs[0]
      );
    };
    assert!(fx.enabled);
    assert_eq!(fx.color, ArgbColor::new(183, 166, 167, 212));
    assert_eq!(fx.blend_mode, BlendMode::Screen);
    // check for unspecified data in binary-spec.
    assert!(fx.remaining_data.is_empty());

    assert_eq!(artwork.layers[2].name, "Layer 3");
    assert_eq!(artwork.layers[2].fxs.len(), 2);
    let Fx::Outline(fx) = &artwork.layers[2].fxs[0] else {
      panic!(
        "expected Fx::Outline, actual {:?}",
        &artwork.layers[2].fxs[0]
      );
    };
    assert!(fx.enabled);
    assert_eq!(
      fx.corners,
      Corners {
        top_left: true,
        top: true,
        right: true,
        left: true,
        bottom: true,
        ..Default::default()
      }
    );
    assert_eq!(fx.ignored_colors.len(), 1);
    assert_eq!(fx.ignored_colors[0], ArgbColor::new(121, 58, 128, 255));
    assert!(fx.is_outside);
    assert!(fx.is_water_color_on);
    // check for unspecified data in binary-spec.
    assert!(fx.remaining_data.is_empty());

    let Fx::AntiAliasing(fx) = &artwork.layers[2].fxs[1] else {
      panic!(
        "expected Fx::AntiAliasing, actual {:?}",
        &artwork.layers[2].fxs[1]
      );
    };
    assert!(fx.enabled);
    assert_eq!(fx.corners.len(), 7);
    assert_eq!(
      fx.corners[0],
      Corners {
        top: true,
        left: true,
        bottom_left: true,
        ..Default::default()
      }
    );
    assert_eq!(
      fx.corners[1],
      Corners {
        top: true,
        right: true,
        bottom_right: true,
        ..Default::default()
      }
    );
    assert_eq!(
      fx.corners[2],
      Corners {
        top_left: true,
        left: true,
        bottom: true,
        ..Default::default()
      }
    );
    assert_eq!(
      fx.corners[3],
      Corners {
        top_right: true,
        right: true,
        bottom: true,
        ..Default::default()
      }
    );
    assert_eq!(
      fx.corners[4],
      Corners {
        top: true,
        top_right: true,
        left: true,
        ..Default::default()
      }
    );
    assert_eq!(
      fx.corners[5],
      Corners {
        left: true,
        bottom: true,
        bottom_right: true,
        ..Default::default()
      }
    );
    assert_eq!(
      fx.corners[6],
      Corners {
        right: true,
        bottom_left: true,
        bottom: true,
        ..Default::default()
      }
    );
    assert_eq!(fx.intensity, 0.5);
    // check for unspecified data in binary-spec.
    assert!(fx.remaining_data.is_empty());
  }

  #[test]
  fn test_parse_layer_frame_data() {
    let path = "assets/fixtures/layer-frame.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert_eq!(artwork.layers.len(), 2);
    assert_eq!(artwork.layers[0].frames.len(), 3);
    assert_eq!(artwork.layers[1].frames.len(), 3);
    let frame1 = &artwork.layers[0].frames[0];
    assert_eq!(frame1.duration, 155);
    assert!(!frame1.selected);
    assert_eq!(frame1.opacity, f16::from_f32(2.0));
    assert_eq!(frame1.z_index, 0);
    let frame2 = &artwork.layers[0].frames[1];
    assert_eq!(frame2.duration, 155);
    assert!(frame2.selected);
    assert_eq!(frame2.opacity, f16::from_f32(2.0));
    assert_eq!(frame2.z_index, 0);
    let frame3 = &artwork.layers[0].frames[2];
    assert_eq!(frame3.duration, 100);
    assert!(!frame3.selected);
    assert_eq!(frame3.opacity, f16::from_f32(2.0));
    assert_eq!(frame3.z_index, 0);
    assert_eq!(frame1.id, artwork.layers[1].frames[0].id);
    assert_eq!(frame2.id, artwork.layers[1].frames[1].id);
    assert_eq!(frame3.id, artwork.layers[1].frames[2].id);

    // check for unspecified data in binary-spec.
    assert!(artwork.layers[0].frames[0].remaining_data.is_empty());
  }

  #[test]
  fn test_parse_frame_custom_data() {
    let path = "assets/fixtures/custom_data.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    let CustomData::String(content) = &artwork.layers[0].frames[0].custom_datas[0] else {
      panic!(
        "expected CustomData::String, actual {:?}",
        &artwork.layers[1].fxs[0]
      );
    };
    assert_eq!(content.content, "foo");
    let CustomData::String(content) = &artwork.layers[0].frames[1].custom_datas[0] else {
      panic!(
        "expected CustomData::String, actual {:?}",
        &artwork.layers[1].fxs[0]
      );
    };
    assert_eq!(content.content, "bar");
  }

  #[test]
  fn test_parse_frame_content_data() {
    let path = "assets/fixtures/frame_content.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert_eq!(artwork.layers[0].frames.len(), 4);
    assert_eq!(artwork.layers[1].frames.len(), 4);
    assert_eq!(artwork.layers[2].frames.len(), 4);
    assert_ne!(
      artwork.layers[0].frames[0].content_id,
      artwork.layers[0].frames[1].content_id
    );
    assert_eq!(
      artwork.layers[0].frames[0].content_id,
      artwork.layers[0].frames[2].content_id
    );
    assert_ne!(
      artwork.layers[0].frames[0].content_id,
      artwork.layers[0].frames[3].content_id
    );
    assert_ne!(
      artwork.layers[0].frames[1].content_id,
      artwork.layers[0].frames[2].content_id
    );
    assert_ne!(
      artwork.layers[0].frames[1].content_id,
      artwork.layers[0].frames[3].content_id
    );
    assert_ne!(
      artwork.layers[0].frames[2].content_id,
      artwork.layers[0].frames[3].content_id
    );
    assert_ne!(
      artwork.layers[1].frames[0].content_id,
      artwork.layers[1].frames[1].content_id
    );
    assert_ne!(
      artwork.layers[1].frames[0].content_id,
      artwork.layers[1].frames[2].content_id
    );
    assert_ne!(
      artwork.layers[1].frames[0].content_id,
      artwork.layers[1].frames[3].content_id
    );
    assert_eq!(
      artwork.layers[1].frames[1].content_id,
      artwork.layers[1].frames[2].content_id
    );
    assert_ne!(
      artwork.layers[1].frames[1].content_id,
      artwork.layers[1].frames[3].content_id
    );
    assert_ne!(
      artwork.layers[1].frames[2].content_id,
      artwork.layers[1].frames[3].content_id
    );
    assert_ne!(
      artwork.layers[2].frames[0].content_id,
      artwork.layers[2].frames[1].content_id
    );
    assert_ne!(
      artwork.layers[2].frames[0].content_id,
      artwork.layers[2].frames[2].content_id
    );
    assert_ne!(
      artwork.layers[2].frames[0].content_id,
      artwork.layers[2].frames[3].content_id
    );
    assert_ne!(
      artwork.layers[2].frames[1].content_id,
      artwork.layers[2].frames[2].content_id
    );
    assert_ne!(
      artwork.layers[2].frames[1].content_id,
      artwork.layers[2].frames[3].content_id
    );
    assert_ne!(
      artwork.layers[2].frames[2].content_id,
      artwork.layers[2].frames[3].content_id
    );
    // collect unique content_ids
    let mut uniq_ids: Vec<&str> = vec![];
    for i in 0..artwork.layers.len() {
      for j in 0..artwork.layers[i].frames.len() {
        if uniq_ids
          .iter()
          .all(|id| id != &artwork.layers[i].frames[j].content_id)
        {
          uniq_ids.push(&artwork.layers[i].frames[j].content_id);
        }
      }
    }
    assert_eq!(uniq_ids.len(), artwork.frame_contents.len());
    assert!(
      get_frame_content_by_indices(&artwork, 0, 0)
        ._image
        .as_ref()
        .is_some_and(|image| image.iter().any(|color| color != &ArgbColor::default()))
    );
    assert!(
      get_frame_content_by_indices(&artwork, 0, 1)
        ._image
        .as_ref()
        .is_some_and(|image| image.iter().all(|color| color == &ArgbColor::default()))
    );
    assert!(
      get_frame_content_by_indices(&artwork, 0, 3)
        ._image
        .as_ref()
        .is_some_and(|image| image.iter().all(|color| color == &ArgbColor::default()))
    );
    assert!(
      get_frame_content_by_indices(&artwork, 1, 0)
        ._image
        .as_ref()
        .is_some_and(|image| image.iter().all(|color| color == &ArgbColor::default()))
    );
    assert!(
      get_frame_content_by_indices(&artwork, 1, 1)
        ._image
        .as_ref()
        .is_some_and(|image| image.iter().any(|color| color != &ArgbColor::default()))
    );
    assert!(
      get_frame_content_by_indices(&artwork, 1, 3)
        ._image
        .as_ref()
        .is_some_and(|image| image.iter().all(|color| color == &ArgbColor::default()))
    );
    assert!(
      get_frame_content_by_indices(&artwork, 2, 0)
        ._image
        .as_ref()
        .is_some_and(|image| image.iter().all(|color| color == &ArgbColor::default()))
    );
    assert!(
      get_frame_content_by_indices(&artwork, 2, 1)
        ._image
        .as_ref()
        .is_some_and(|image| image.iter().any(|color| color != &ArgbColor::default()))
    );
    assert!(
      get_frame_content_by_indices(&artwork, 2, 2)
        ._image
        .as_ref()
        .is_some_and(|image| image.iter().all(|color| color == &ArgbColor::default()))
    );
    assert!(
      get_frame_content_by_indices(&artwork, 2, 3)
        ._image
        .as_ref()
        .is_some_and(|image| image.iter().all(|color| color == &ArgbColor::default()))
    );

    // check for unspecified data in binary-spec.
    assert!(artwork.frame_contents[0].remaining_data.is_empty());
    assert!(artwork.frame_contents[1].remaining_data.is_empty());
    assert!(artwork.frame_contents[2].remaining_data.is_empty());
  }

  #[test]
  fn test_parse_palette_data() {
    let path = "assets/fixtures/palette.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert_eq!(artwork.palette.len(), 4);
    assert_eq!(artwork.palette[0], ArgbColor::new(0, 0, 0, 255));
    assert_eq!(artwork.palette[1], ArgbColor::new(255, 255, 255, 255));
    assert_eq!(artwork.palette[2], ArgbColor::new(14, 112, 32, 179));
    assert_eq!(artwork.palette[3], ArgbColor::new(255, 0, 0, 255));
    assert_eq!(artwork.palette_organization, PaletteOrganization::Packed);
  }

  #[test]
  fn test_parse_palette_anywhere_data() {
    let path = "assets/fixtures/palette-anywhere.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert_eq!(artwork.palette.len(), 7);
    let PaletteOrganization::Anywhere(content) = &artwork.palette_organization else {
      panic!("expected PaletteOrganization::Anywhere");
    };
    assert_eq!(content.size, Size::new(9, 2));
    assert_eq!(
      content.arrangements,
      vec![
        false, true, true, false, true, false, false, false, true, false, true, true, true, false,
        false, false, false, false,
      ]
    );

    // check for unspecified data in binary-spec.
    assert!(content.remaining_data.is_empty());
  }

  #[test]
  fn test_parse_reference_layer_data() {
    let path = "assets/fixtures/reference_layer.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert_eq!(artwork.reference_layers.len(), 2);
    // Reference Layer 1
    assert_eq!(artwork.reference_layers[0].name, "Reference Layer 1");
    assert!(!artwork.reference_layers[0].png_data.is_empty());
    assert_eq!(
      artwork.reference_layers[0].opacity,
      f16::from_f32(0.7001953)
    );
    assert!(!artwork.reference_layers[0].visible);
    assert!(!artwork.reference_layers[0].selected);
    assert_eq!(
      artwork.reference_layers[0].bounds,
      Rect {
        origin: Coordinate { x: 16, y: 0 },
        size: Size {
          width: 48,
          height: 48,
        },
      }
    );
    assert_eq!(artwork.reference_layers[0].angle, 0.0);
    assert_eq!(
      artwork.reference_layers[0].color,
      ArgbColor::new(255, 0, 0, 255)
    );
    assert!(!artwork.reference_layers[0].flip_axes.vertical);
    assert!(!artwork.reference_layers[0].flip_axes.horizontal);
    // Reference Layer 2
    assert_eq!(artwork.reference_layers[1].name, "Reference Layer 2");
    assert!(!artwork.reference_layers[1].png_data.is_empty());
    assert_eq!(artwork.reference_layers[1].opacity, f16::from_f32(1.0));
    assert!(artwork.reference_layers[1].visible);
    assert!(!artwork.reference_layers[1].selected);
    assert_eq!(
      artwork.reference_layers[1].bounds,
      Rect {
        origin: Coordinate { x: 0, y: 19 },
        size: Size {
          width: 45,
          height: 45,
        },
      }
    );
    assert_eq!(artwork.reference_layers[1].angle, 0.8069841);
    assert_eq!(artwork.reference_layers[1].color, ArgbColor::default());
    assert!(!artwork.reference_layers[1].flip_axes.vertical);
    assert!(artwork.reference_layers[1].flip_axes.horizontal);

    // check for unspecified data in binary-spec.
    assert!(artwork.reference_layers[0].remaining_data.is_empty());
  }

  #[test]
  fn test_parse_reference_image_data() {
    let path = "assets/fixtures/reference_image.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert_eq!(artwork.reference_images.len(), 2);
  }

  #[test]
  fn test_parse_symmetry_line_data() {
    let path = "assets/fixtures/symmetry_line.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert_eq!(artwork.symmetry_lines.len(), 2);
    assert_eq!(
      artwork.symmetry_lines[0].color,
      ArgbColor::new(0, 255, 58, 255)
    );
    assert!(!artwork.symmetry_lines[0].selected);
    assert!(artwork.symmetry_lines[0].enabled);
    assert_eq!(artwork.symmetry_lines[0].origin_x, 16.);
    assert_eq!(artwork.symmetry_lines[0].origin_y, 32.5);
    assert_eq!(artwork.symmetry_lines[0].angle, 2.3561945);
    assert_eq!(artwork.symmetry_lines[0].segment_count, 2);
    assert_eq!(
      artwork.symmetry_lines[0].symmetry_type,
      SymmetryType::Mirror
    );
    assert_eq!(
      artwork.symmetry_lines[1].color,
      ArgbColor::new(0, 8, 255, 255)
    );
    assert!(!artwork.symmetry_lines[1].selected);
    assert!(artwork.symmetry_lines[1].enabled);
    assert_eq!(artwork.symmetry_lines[1].origin_x, 48.0);
    assert_eq!(artwork.symmetry_lines[1].origin_y, 23.5);
    assert_eq!(artwork.symmetry_lines[1].angle, 1.6164448);
    assert_eq!(artwork.symmetry_lines[1].segment_count, 3);
    assert_eq!(
      artwork.symmetry_lines[1].symmetry_type,
      SymmetryType::Rotate
    );

    // check for unspecified data in binary-spec.
    assert!(artwork.symmetry_lines[0].remaining_data.is_empty());
  }

  #[test]
  fn test_parse_tag_data() {
    let path = "assets/fixtures/tag.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert_eq!(artwork.tags.len(), 4);
    // Tag1
    assert_eq!(artwork.tags[0].name, "Tag1");
    assert_eq!(artwork.tags[0].start_index, 0);
    assert_eq!(artwork.tags[0].end_index, 2);
    assert!(!artwork.tags[0].selected);
    assert_eq!(artwork.tags[0].color, ArgbColor::new(0, 0, 0, 255));
    assert_eq!(artwork.tags[0].direction, AnimationDirection::Forward);
    assert_eq!(artwork.tags[0].loop_count, 0);
    assert!(artwork.tags[0].enabled);
    // Tag2
    assert_eq!(artwork.tags[1].name, "Tag2");
    assert_eq!(artwork.tags[1].start_index, 2);
    assert_eq!(artwork.tags[1].end_index, 3);
    assert!(artwork.tags[1].selected);
    assert_eq!(artwork.tags[1].color, ArgbColor::new(255, 0, 0, 255));
    assert_eq!(artwork.tags[1].direction, AnimationDirection::Backward);
    assert_eq!(artwork.tags[1].loop_count, 1);
    assert!(artwork.tags[1].enabled);
    // Tag3
    assert_eq!(artwork.tags[2].name, "Tag3");
    assert_eq!(artwork.tags[2].start_index, 4);
    assert_eq!(artwork.tags[2].end_index, 5);
    assert!(!artwork.tags[2].selected);
    assert_eq!(artwork.tags[2].color, ArgbColor::new(0, 0, 0, 255));
    assert_eq!(artwork.tags[2].direction, AnimationDirection::PingPong);
    assert_eq!(artwork.tags[2].loop_count, 3);
    assert!(!artwork.tags[2].enabled);
    // Tag4
    assert_eq!(artwork.tags[3].name, "Tag4");
    assert_eq!(artwork.tags[3].start_index, 6);
    assert_eq!(artwork.tags[3].end_index, 7);
    assert!(!artwork.tags[3].selected);
    assert_eq!(artwork.tags[3].color, ArgbColor::new(0, 0, 0, 255));
    assert_eq!(artwork.tags[3].direction, AnimationDirection::PingPong);
    assert_eq!(artwork.tags[3].loop_count, 0);
    assert!(artwork.tags[3].enabled);

    // check for unspecified data in binary-spec.
    assert!(artwork.tags[0].remaining_data.is_empty());
  }

  #[test]
  fn test_parse_tilemap_data() {
    let path = "assets/fixtures/tilemap.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert_eq!(artwork.tilesets.len(), 3);
    assert_eq!(artwork.tilemap_layers.len(), 3);
    assert_eq!(artwork.tilemap_frame_contents.len(), 5);
    // Tileset 1
    assert_eq!(artwork.tilesets[0].name, "Tileset 1");
    assert_eq!(artwork.tilesets[0].tile_size, Size::new(16, 16));
    assert_eq!(artwork.tilesets[0]._tile_images.as_ref().unwrap().len(), 3);
    assert_eq!(artwork.tilesets[0].tiles_per_row, 6);
    assert_eq!(artwork.tilesets[0].grid_color, ArgbColor::new(0, 0, 0, 255));
    assert_eq!(
      artwork.tilesets[0].palette_organization,
      TilesetPaletteOrganization::Packed
    );
    // Tileset 2
    assert_eq!(artwork.tilesets[1].name, "Tileset 2");
    assert_eq!(artwork.tilesets[1].tile_size, Size::new(16, 16));
    assert_eq!(artwork.tilesets[1]._tile_images.as_ref().unwrap().len(), 2);
    assert_eq!(artwork.tilesets[1].tiles_per_row, 6);
    assert_eq!(
      artwork.tilesets[1].grid_color,
      ArgbColor::new(255, 0, 0, 255)
    );
    let TilesetPaletteOrganization::Anywhere(content) = &artwork.tilesets[1].palette_organization
    else {
      panic!("expected TilesetPaletteOrganization::Anywhere");
    };
    assert_eq!(content.arrangements, vec![false, true, false]);
    // check for unspecified data in binary-spec.
    assert!(content.remaining_data.is_empty());
    // Tileset 3
    assert_eq!(artwork.tilesets[2].name, "Tileset 3");
    assert_eq!(artwork.tilesets[2].tile_size, Size::new(16, 16));
    assert_eq!(artwork.tilesets[2]._tile_images.as_ref().unwrap().len(), 0);
    assert_eq!(artwork.tilesets[2].tiles_per_row, 6);
    assert_eq!(artwork.tilesets[2].grid_color, ArgbColor::new(0, 0, 0, 255));
    assert_eq!(
      artwork.tilesets[2].palette_organization,
      TilesetPaletteOrganization::Packed
    );
    // TilemapFrameContent 1
    assert_eq!(
      artwork.tilemap_frame_contents[0].tile_size,
      Size::new(16, 16)
    );
    assert_eq!(
      artwork.tilemap_frame_contents[0].tiles,
      vec![
        TilemapFrameContent::unassigned_tile(),
        2,
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        1,
        TilemapFrameContent::unassigned_tile(),
        0,
        0,
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        1,
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
      ]
    );
    // TilemapFrameContent 2
    assert_eq!(
      artwork.tilemap_frame_contents[1].tile_size,
      Size::new(16, 16)
    );
    assert_eq!(
      artwork.tilemap_frame_contents[1].tiles,
      vec![
        1,
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        1,
        0,
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        0,
        1,
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
      ]
    );
    // TilemapFrameContent 3
    assert_eq!(
      artwork.tilemap_frame_contents[2].tile_size,
      Size::new(16, 16)
    );
    assert_eq!(
      artwork.tilemap_frame_contents[2].tiles,
      vec![
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
      ]
    );
    // TilemapFrameContent 4
    assert_eq!(
      artwork.tilemap_frame_contents[3].tile_size,
      Size::new(16, 16)
    );
    assert_eq!(
      artwork.tilemap_frame_contents[3].tiles,
      vec![
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
      ]
    );
    // TilemapFrameContent 5
    assert_eq!(
      artwork.tilemap_frame_contents[4].tile_size,
      Size::new(16, 16)
    );
    assert_eq!(
      artwork.tilemap_frame_contents[4].tiles,
      vec![
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
        TilemapFrameContent::unassigned_tile(),
      ]
    );
    // Tilemap Layer 1
    assert_eq!(artwork.tilemap_layers[0].name, "Tilemap Layer 1");
    assert_eq!(artwork.tilemap_layers[0].frames.len(), 2);
    assert_eq!(artwork.tilemap_layers[0].opacity, f16::from_f32(1.));
    assert!(artwork.tilemap_layers[0].visible);
    assert!(!artwork.tilemap_layers[0].locked);
    assert!(artwork.tilemap_layers[0].selected);
    assert!(!artwork.tilemap_layers[0].alpha_locked);
    assert_eq!(artwork.tilemap_layers[0].blend_mode, BlendMode::Normal);
    assert!(!artwork.tilemap_layers[0].linked);
    assert_eq!(
      artwork.tilemap_layers[0].color,
      ArgbColor::new(0, 255, 0, 255)
    );
    // Tilemap Layer 2
    assert_eq!(artwork.tilemap_layers[1].name, "Tilemap Layer 2");
    assert_eq!(artwork.tilemap_layers[1].frames.len(), 2);
    assert_eq!(artwork.tilemap_layers[1].opacity, f16::from_f32(0.8100586));
    assert!(artwork.tilemap_layers[1].visible);
    assert!(artwork.tilemap_layers[1].locked);
    assert!(!artwork.tilemap_layers[1].selected);
    assert!(!artwork.tilemap_layers[1].alpha_locked);
    assert_eq!(artwork.tilemap_layers[1].blend_mode, BlendMode::Normal);
    assert!(artwork.tilemap_layers[1].linked);
    assert_eq!(artwork.tilemap_layers[1].color, ArgbColor::default());
    // Tilemap Layer 3
    assert_eq!(artwork.tilemap_layers[2].name, "Tilemap Layer 3");
    assert_eq!(artwork.tilemap_layers[2].frames.len(), 2);
    assert_eq!(artwork.tilemap_layers[2].opacity, f16::from_f32(1.));
    assert!(!artwork.tilemap_layers[2].visible);
    assert!(!artwork.tilemap_layers[2].locked);
    assert!(!artwork.tilemap_layers[2].selected);
    assert!(artwork.tilemap_layers[2].alpha_locked);
    assert_eq!(artwork.tilemap_layers[2].blend_mode, BlendMode::Normal);
    assert!(!artwork.tilemap_layers[2].linked);
    assert_eq!(artwork.tilemap_layers[2].color, ArgbColor::default());

    // check for unspecified data in binary-spec.
    assert!(artwork.tilesets[0].remaining_data.is_empty());
    assert!(artwork.tilemap_frame_contents[0].remaining_data.is_empty());
    assert!(artwork.tilemap_layers[0].remaining_data.is_empty());
  }

  #[test]
  fn test_parse_color_depth_indexed_data() {
    let path = "assets/fixtures/color_depth-indexed.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert_eq!(artwork.color_depth, ColorDepth::Indexed);
  }

  #[test]
  fn test_parse_canvas_grid_data() {
    let path = "assets/fixtures/canvas_grid.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert_eq!(artwork.canvas_grid.size, Size::new(24, 24));
    assert_eq!(artwork.canvas_grid.coordinate, Coordinate { x: 0, y: 0 });
    assert_eq!(
      artwork.canvas_grid.first_color,
      ArgbColor::new(255, 0, 0, 255)
    );
    assert_eq!(
      artwork.canvas_grid.second_color,
      ArgbColor::new(0, 0, 191, 191)
    );

    // check for unspecified data in binary-spec.
    assert!(artwork.canvas_grid.remaining_data.is_empty());
  }

  #[test]
  fn test_parse_guideline_grid_data() {
    let path = "assets/fixtures/guideline-grid.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    let GuideLine::Grid(content) = &artwork.guide_line else {
      panic!("expected GuideLine::Grid");
    };
    assert_eq!(content.size, Size::new(20, 20));
    assert_eq!(content.color, ArgbColor::new(0, 0, 255, 255));
    assert!(content.visible);
    assert!(!content.is_shown_in_preview);
    assert_eq!(content.coordinate, Coordinate { x: 0, y: 0 });

    // check for unspecified data in binary-spec.
    assert!(content.remaining_data.is_empty());
  }

  #[test]
  fn test_parse_guideline_isometric_data() {
    let path = "assets/fixtures/guideline-isometric.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    let GuideLine::Isometric(content) = &artwork.guide_line else {
      panic!("expected GuideLine::Isometric");
    };
    assert_eq!(content.size, Size::new(18, 18));
    assert_eq!(content.color, ArgbColor::new(0, 0, 255, 255));
    assert!(content.visible);
    assert!(content.is_shown_in_preview);
    assert!(!content.is_shown_vertical_line);
    assert_eq!(content.coordinate, Coordinate { x: 0, y: 0 });

    // check for unspecified data in binary-spec.
    assert!(content.remaining_data.is_empty());
  }

  #[test]
  fn test_parse_guideline_perspective_data() {
    let path = "assets/fixtures/guideline-perspective.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    let GuideLine::Perspective(content) = &artwork.guide_line else {
      panic!("expected GuideLine::Perspective");
    };
    assert_eq!(content.x_coordinates, vec![16.05, 41.3]);
    assert_eq!(content.y_coordinates, vec![16.999998, 45.8]);
    assert_eq!(content.line_counts, vec![8, 5]);
    assert_eq!(
      content.colors,
      vec![
        ArgbColor::new(0, 0, 255, 255),
        ArgbColor::new(255, 0, 0, 255)
      ]
    );
    assert!(content.visible);
    assert!(!content.is_shown_in_preview);

    // check for unspecified data in binary-spec.
    assert!(content.remaining_data.is_empty());
  }

  #[test]
  fn test_parse_post_processor_crt_data() {
    let path = "assets/fixtures/post_processor-crt.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert_eq!(artwork.post_processors.len(), 1);
    let PostProcessor::Crt(content) = &artwork.post_processors[0] else {
      panic!("expected PostProcessor::Crt");
    };
    assert!(content.is_pixel_independent);
    assert_eq!(content.scan_line_intensity, 0.1);
    assert_eq!(content.glow_intensity, 0.17);
    assert!(content.enabled);

    // check for unspecified data in binary-spec.
    assert!(content.remaining_data.is_empty());
  }

  #[test]
  fn test_parse_post_processor_vignette_and_bloom_data() {
    let path = "assets/fixtures/post_processor-vignette-bloom.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert_eq!(artwork.post_processors.len(), 2);
    let PostProcessor::Vignette(content) = &artwork.post_processors[0] else {
      panic!("expected PostProcessor::Vignette");
    };
    assert!(!content.is_pixel_independent);
    assert_eq!(content.color, ArgbColor::new(0, 255, 0, 255));
    assert_eq!(content.intensity, 0.8);
    assert!(content.enabled);
    let PostProcessor::Bloom(content) = &artwork.post_processors[1] else {
      panic!("expected PostProcessor::Bloom");
    };
    assert!(content.is_pixel_independent);
    assert_eq!(content.threshold, 0.4549019607843137);
    assert_eq!(content.intensity, 0.3);
    assert_eq!(content.radius, 0.04);
    assert!(content.enabled);

    // check for unspecified data in binary-spec.
    assert!(content.remaining_data.is_empty());
  }

  #[test]
  fn test_parse_post_processor_round_pixel_data() {
    let path = "assets/fixtures/post_processor-round_pixel.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert_eq!(artwork.post_processors.len(), 1);
    let PostProcessor::RoundPixel(content) = &artwork.post_processors[0] else {
      panic!("expected PostProcessor::RoundPixel");
    };
    assert!(content.is_contiguous);
    assert_eq!(content.background_color, ArgbColor::new(0, 0, 255, 255));
    assert_eq!(content.intensity, 0.45);
    assert!(content.enabled);

    // check for unspecified data in binary-spec.
    assert!(content.remaining_data.is_empty());
  }

  #[test]
  fn test_parse_timelapse_data() {
    let path = "assets/fixtures/timelapse.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert!(artwork.is_need_timelapse);
  }

  #[test]
  fn test_parse_tiled_corners_data() {
    let path = "assets/fixtures/tiled_corners.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert_eq!(
      artwork.tiled_corners,
      Corners {
        top_left: true,
        top: false,
        top_right: false,
        left: true,
        right: false,
        bottom_left: false,
        bottom: true,
        bottom_right: true,
      }
    );
  }

  #[test]
  fn test_parse_modifier_speed_multiplier_data() {
    let path = "assets/fixtures/modifier-speed_multiplier.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    // NOTE: In the latest app version,
    // the speed multiplier is applied instantly to each frame within the app
    // and is not saved as data of modifier's field.
    assert_eq!(artwork.modifiers.len(), 0);
  }

  #[test]
  fn test_parse_pixel_size_data() {
    let path = "assets/fixtures/pixel_size.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert_eq!(artwork.canvas_size, Size::new(64, 64));
    assert_eq!(artwork.pixel_size, Size::new(2, 2));
  }

  #[test]
  fn test_parse_magic_layer_parallax_data() {
    let path = "assets/fixtures/magic_layer-parallax.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert_eq!(artwork.entries.len(), 4);
    assert_eq!(artwork.magic_layers.len(), 3);
    assert_eq!(artwork.entries[1].id, artwork.magic_layers[0].id);
    assert_eq!(artwork.entries[2].id, artwork.magic_layers[1].id);
    assert_eq!(artwork.entries[3].id, artwork.magic_layers[2].id);

    // Magic Layer 1
    assert_eq!(artwork.magic_layers[0].name, "Magic Layer 1");
    assert_eq!(artwork.magic_layers[0].frames.len(), 8);
    assert_eq!(artwork.magic_layers[0].opacity, f16::from_f32(1.0));
    assert!(artwork.magic_layers[0].visible);
    assert!(!artwork.magic_layers[0].locked);
    assert!(artwork.magic_layers[0].selected);
    assert!(!artwork.magic_layers[0].alpha_locked);
    assert_eq!(artwork.magic_layers[0].blend_mode, BlendMode::Normal);
    assert!(artwork.magic_layers[0].cropping_masks.is_empty());
    assert!(artwork.magic_layers[0].clipping_masks.is_empty());
    assert_eq!(
      artwork.magic_layers[0].color,
      ArgbColor::new(135, 102, 199, 255)
    );
    assert!(artwork.magic_layers[0].fxs.is_empty());
    let Magic::Parallax(parallax1) = &artwork.magic_layers[0].magics[0] else {
      panic!("expected Magic::Parallax");
    };
    assert!(parallax1.enabled);
    assert_eq!(parallax1.x, -7);
    assert_eq!(parallax1.y, 0);
    assert_eq!(parallax1._unused, 0);
    assert!(artwork.magic_layers[0].remaining_data.is_empty());
    // Magic Layer 2
    assert_eq!(artwork.magic_layers[1].name, "Magic Layer 2");
    assert_eq!(artwork.magic_layers[1].frames.len(), 8);
    assert_eq!(artwork.magic_layers[1].opacity, f16::from_f32(1.0));
    assert!(artwork.magic_layers[1].visible);
    assert!(artwork.magic_layers[1].locked);
    assert!(!artwork.magic_layers[1].selected);
    assert!(!artwork.magic_layers[1].alpha_locked);
    assert_eq!(artwork.magic_layers[1].blend_mode, BlendMode::Normal);
    assert!(artwork.magic_layers[1].cropping_masks.is_empty());
    assert!(artwork.magic_layers[1].clipping_masks.is_empty());
    assert_eq!(artwork.magic_layers[1].color, ArgbColor::default());
    assert!(artwork.magic_layers[1].fxs.is_empty());
    let Magic::Parallax(parallax2) = &artwork.magic_layers[1].magics[0] else {
      panic!("expected Magic::Parallax");
    };
    assert!(parallax2.enabled);
    assert_eq!(parallax2.x, 0);
    assert_eq!(parallax2.y, 8);
    assert_eq!(parallax2._unused, 0);
    assert!(artwork.magic_layers[1].remaining_data.is_empty());
    // Magic Layer 3
    assert_eq!(artwork.magic_layers[2].name, "Magic Layer 3");
    assert_eq!(artwork.magic_layers[2].frames.len(), 8);
    assert_eq!(artwork.magic_layers[2].opacity, f16::from_f32(1.0));
    assert!(!artwork.magic_layers[2].visible);
    assert!(!artwork.magic_layers[2].locked);
    assert!(!artwork.magic_layers[2].selected);
    assert!(!artwork.magic_layers[2].alpha_locked);
    assert_eq!(artwork.magic_layers[2].blend_mode, BlendMode::Normal);
    assert!(artwork.magic_layers[2].cropping_masks.is_empty());
    assert!(artwork.magic_layers[2].clipping_masks.is_empty());
    assert_eq!(artwork.magic_layers[2].color, ArgbColor::default());
    assert!(artwork.magic_layers[2].fxs.is_empty());
    let Magic::Parallax(parallax3) = &artwork.magic_layers[2].magics[0] else {
      panic!("expected Magic::Parallax");
    };
    assert!(parallax3.enabled);
    assert_eq!(parallax3.x, 4);
    assert_eq!(parallax3.y, 0);
    assert_eq!(parallax3._unused, 0);
    assert!(artwork.magic_layers[2].remaining_data.is_empty());
  }

  #[test]
  fn test_parse_magic_layer_skewing_data() {
    let path = "assets/fixtures/magic_layer-skewing.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert_eq!(artwork.entries.len(), 3);
    assert_eq!(artwork.magic_layers.len(), 2);
    assert_eq!(artwork.entries[1].id, artwork.magic_layers[0].id);
    assert_eq!(artwork.entries[2].id, artwork.magic_layers[1].id);

    // Magic Layer 1
    assert_eq!(artwork.magic_layers[0].name, "Magic Layer 1");
    assert_eq!(artwork.magic_layers[0].frames.len(), 6);
    assert_eq!(artwork.magic_layers[0].opacity, f16::from_f32(1.0));
    assert!(artwork.magic_layers[0].visible);
    assert!(!artwork.magic_layers[0].locked);
    assert!(!artwork.magic_layers[0].selected);
    assert!(!artwork.magic_layers[0].alpha_locked);
    assert_eq!(artwork.magic_layers[0].blend_mode, BlendMode::Normal);
    assert!(artwork.magic_layers[0].cropping_masks.is_empty());
    assert!(artwork.magic_layers[0].clipping_masks.is_empty());
    let Magic::Skewing(skewing1) = &artwork.magic_layers[0].magics[0] else {
      panic!("expected Magic::Skewing");
    };
    assert!(skewing1.enabled);
    assert_eq!(skewing1.axis, Axis::Horizontal);
    assert_eq!(skewing1.step, 1);
    assert_eq!(skewing1.size, 6);
    assert_eq!(skewing1.count, 2);
    assert!(artwork.magic_layers[0].remaining_data.is_empty());
    // Magic Layer 2
    assert_eq!(artwork.magic_layers[1].name, "Magic Layer 2");
    assert_eq!(artwork.magic_layers[1].frames.len(), 6);
    assert_eq!(artwork.magic_layers[1].opacity, f16::from_f32(1.0));
    assert!(artwork.magic_layers[1].visible);
    assert!(!artwork.magic_layers[1].locked);
    assert!(artwork.magic_layers[1].selected);
    assert!(!artwork.magic_layers[1].alpha_locked);
    assert_eq!(artwork.magic_layers[1].blend_mode, BlendMode::Normal);
    assert!(artwork.magic_layers[1].cropping_masks.is_empty());
    assert!(artwork.magic_layers[1].clipping_masks.is_empty());
    let Magic::Skewing(skewing2) = &artwork.magic_layers[1].magics[0] else {
      panic!("expected Magic::Skewing");
    };
    assert!(skewing1.enabled);
    assert_eq!(skewing2.axis, Axis::Vertical);
    assert_eq!(skewing2.step, 2);
    assert_eq!(skewing2.size, 3);
    assert_eq!(skewing2.count, 4);
    assert!(artwork.magic_layers[1].remaining_data.is_empty());
  }

  #[test]
  fn test_parse_magic_layer_tween_data() {
    let path = "assets/fixtures/magic_layer-tween.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert_eq!(artwork.entries.len(), 3);
    assert_eq!(artwork.magic_layers.len(), 2);
    assert_eq!(artwork.entries[1].id, artwork.magic_layers[0].id);
    assert_eq!(artwork.entries[2].id, artwork.magic_layers[1].id);

    // Magic Layer 1
    assert_eq!(artwork.magic_layers[0].name, "Magic Layer 1");
    assert_eq!(artwork.magic_layers[0].frames.len(), 12);
    assert_eq!(artwork.magic_layers[0].opacity, f16::from_f32(1.0));
    assert!(artwork.magic_layers[0].visible);
    assert!(!artwork.magic_layers[0].locked);
    assert!(!artwork.magic_layers[0].selected);
    assert!(!artwork.magic_layers[0].alpha_locked);
    assert_eq!(artwork.magic_layers[0].blend_mode, BlendMode::Normal);
    assert!(artwork.magic_layers[0].cropping_masks.is_empty());
    assert!(artwork.magic_layers[0].clipping_masks.is_empty());
    let Magic::Tween(tween1) = &artwork.magic_layers[0].magics[0] else {
      panic!("expected Magic::Tween");
    };
    assert!(tween1.enabled);
    assert_eq!(tween1.curve, Curve::EaseIn);
    assert_eq!(tween1.properties.len(), 2);
    let MagicProperty::ColorAdjustment(color_adjuestment) = &tween1.properties[0] else {
      panic!("expected MagicProperty::ColorAdjustment");
    };
    assert_eq!(color_adjuestment.first_value, 0.);
    assert_eq!(color_adjuestment.second_value, 0.25);
    assert_eq!(color_adjuestment.third_value, -0.29);
    assert_eq!(color_adjuestment.alpha_shift, 0.26);
    let MagicProperty::Scale(scaling) = &tween1.properties[1] else {
      panic!("expected MagicProperty::Scale");
    };
    assert_eq!(scaling.top, 2);
    assert_eq!(scaling.bottom, 3);
    assert_eq!(scaling.left, -6);
    assert_eq!(scaling.right, 5);
    assert_eq!(tween1.frame_count, 7);
    assert!(tween1.auto_reverse);
    assert_eq!(tween1.loop_count, 0);
    assert!(artwork.magic_layers[0].remaining_data.is_empty());
    // Magic Layer 2
    assert_eq!(artwork.magic_layers[1].name, "Magic Layer 2");
    assert_eq!(artwork.magic_layers[1].frames.len(), 12);
    assert_eq!(artwork.magic_layers[1].opacity, f16::from_f32(1.0));
    assert!(artwork.magic_layers[1].visible);
    assert!(!artwork.magic_layers[1].locked);
    assert!(artwork.magic_layers[1].selected);
    assert!(!artwork.magic_layers[1].alpha_locked);
    assert_eq!(artwork.magic_layers[1].blend_mode, BlendMode::Normal);
    assert!(artwork.magic_layers[1].cropping_masks.is_empty());
    assert!(artwork.magic_layers[1].clipping_masks.is_empty());
    let Magic::Tween(tween1) = &artwork.magic_layers[1].magics[0] else {
      panic!("expected Magic::Tween");
    };
    assert!(tween1.enabled);
    assert_eq!(tween1.curve, Curve::Smooth);
    assert_eq!(tween1.properties.len(), 2);
    let MagicProperty::Rotation(rotation) = &tween1.properties[0] else {
      panic!("expected MagicProperty::Rotation");
    };
    assert_eq!(rotation.angle, 180. / 180. * PI);
    let MagicProperty::Displacement(displacement) = &tween1.properties[1] else {
      panic!("expected MagicProperty::Displacement");
    };
    assert_eq!(displacement.displacement.x, 5);
    assert_eq!(displacement.displacement.y, -4);
    assert_eq!(tween1.frame_count, 12);
    assert!(!tween1.auto_reverse);
    assert_eq!(tween1.loop_count, 3);
    assert!(artwork.magic_layers[1].remaining_data.is_empty());
  }

  #[test]
  fn test_parse_magic_layer_wave_data() {
    let path = "assets/fixtures/magic_layer-wave.px";
    let file_data = std::fs::read(path).unwrap();
    let file = Artwork::read(&file_data);

    assert!(file.is_ok());

    let artwork = file.unwrap();
    assert_eq!(artwork.entries.len(), 4);
    assert_eq!(artwork.magic_layers.len(), 3);
    assert_eq!(artwork.entries[1].id, artwork.magic_layers[0].id);
    assert_eq!(artwork.entries[2].id, artwork.magic_layers[1].id);

    // Magic Layer 1
    assert_eq!(artwork.magic_layers[0].name, "Magic Layer 1");
    assert_eq!(artwork.magic_layers[0].frames.len(), 10);
    assert_eq!(artwork.magic_layers[0].opacity, f16::from_f32(1.0));
    assert!(artwork.magic_layers[0].visible);
    assert!(!artwork.magic_layers[0].locked);
    assert!(artwork.magic_layers[0].selected);
    assert!(!artwork.magic_layers[0].alpha_locked);
    assert_eq!(artwork.magic_layers[0].blend_mode, BlendMode::Normal);
    assert!(artwork.magic_layers[0].cropping_masks.is_empty());
    assert!(artwork.magic_layers[0].clipping_masks.is_empty());
    let Magic::Wave(wave1) = &artwork.magic_layers[0].magics[0] else {
      panic!("expected Magic::Wave");
    };
    assert!(wave1.enabled);
    assert_eq!(wave1.size, 16);
    assert_eq!(wave1.step, 1);
    assert_eq!(wave1.angle * 180. / PI, 90.);
    assert_eq!(wave1.frame_count, 3);

    // Magic Layer 2
    assert_eq!(artwork.magic_layers[1].name, "Magic Layer 2");
    assert_eq!(artwork.magic_layers[1].frames.len(), 10);
    assert_eq!(artwork.magic_layers[1].opacity, f16::from_f32(1.0));
    assert!(artwork.magic_layers[1].visible);
    assert!(!artwork.magic_layers[1].locked);
    assert!(!artwork.magic_layers[1].selected);
    assert!(!artwork.magic_layers[1].alpha_locked);
    assert_eq!(artwork.magic_layers[1].blend_mode, BlendMode::Normal);
    assert!(artwork.magic_layers[1].cropping_masks.is_empty());
    assert!(artwork.magic_layers[1].clipping_masks.is_empty());
    let Magic::Wave(wave1) = &artwork.magic_layers[1].magics[0] else {
      panic!("expected Magic::Wave");
    };
    assert!(wave1.enabled);
    assert_eq!(wave1.size, 12);
    assert_eq!(wave1.step, 4);
    assert_eq!(wave1.angle * 180. / PI, 20.);
    assert_eq!(wave1.frame_count, 10);

    // Magic Layer 3
    assert_eq!(artwork.magic_layers[2].name, "Magic Layer 3");
    assert_eq!(artwork.magic_layers[2].frames.len(), 10);
    assert_eq!(artwork.magic_layers[2].opacity, f16::from_f32(1.0));
    assert!(artwork.magic_layers[2].visible);
    assert!(!artwork.magic_layers[2].locked);
    assert!(!artwork.magic_layers[2].selected);
    assert!(!artwork.magic_layers[2].alpha_locked);
    assert_eq!(artwork.magic_layers[2].blend_mode, BlendMode::Normal);
    assert!(artwork.magic_layers[2].cropping_masks.is_empty());
    assert!(artwork.magic_layers[2].clipping_masks.is_empty());
    let Magic::Wave(wave2) = &artwork.magic_layers[2].magics[0] else {
      panic!("expected Magic::Wave");
    };
    assert!(wave2.enabled);
    assert_eq!(wave2.size, 12);
    assert_eq!(wave2.step, 1);
    assert_eq!(wave2.angle * 180. / PI, 30.);
    assert_eq!(wave2.frame_count, 10);
  }

  #[test]
  fn test_marshal_simple_data() {
    let path = "assets/fixtures/simple.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_entry_data() {
    let path = "assets/fixtures/entry.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_group_data() {
    let path = "assets/fixtures/group.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_layer_data() {
    let path = "assets/fixtures/layer.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_layer_fx_data() {
    let path = "assets/fixtures/layer-fx.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_layer_frame_data() {
    let path = "assets/fixtures/layer-frame.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_frame_custom_data() {
    let path = "assets/fixtures/custom_data.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_frame_content_data() {
    let path = "assets/fixtures/frame_content.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_palette_data() {
    let path = "assets/fixtures/palette.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_palette_anywhere_data() {
    let path = "assets/fixtures/palette-anywhere.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_reference_layer_data() {
    let path = "assets/fixtures/reference_layer.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_reference_image_data() {
    let path = "assets/fixtures/reference_image.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_symmetry_line_data() {
    let path = "assets/fixtures/symmetry_line.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_tag_data() {
    let path = "assets/fixtures/tag.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_tilemap_data() {
    let path = "assets/fixtures/tilemap.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_color_depth_indexed_data() {
    let path = "assets/fixtures/color_depth-indexed.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_canvas_grid_data() {
    let path = "assets/fixtures/canvas_grid.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_guideline_grid_data() {
    let path = "assets/fixtures/guideline-grid.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_guideline_isometric_data() {
    let path = "assets/fixtures/guideline-isometric.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_guideline_perspective_data() {
    let path = "assets/fixtures/guideline-perspective.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_post_processor_crt_data() {
    let path = "assets/fixtures/post_processor-crt.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_post_processor_vignette_and_bloom_data() {
    let path = "assets/fixtures/post_processor-vignette-bloom.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_post_processor_round_pixel_data() {
    let path = "assets/fixtures/post_processor-round_pixel.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_timelapse_data() {
    let path = "assets/fixtures/timelapse.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_tiled_corners_data() {
    let path = "assets/fixtures/tiled_corners.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_modifier_speed_multiplier_data() {
    let path = "assets/fixtures/modifier-speed_multiplier.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_pixel_size_data() {
    let path = "assets/fixtures/pixel_size.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_magic_layer_parallax_data() {
    let path = "assets/fixtures/magic_layer-parallax.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_magic_layer_skewing_data() {
    let path = "assets/fixtures/magic_layer-skewing.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_magic_layer_tween_data() {
    let path = "assets/fixtures/magic_layer-tween.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  #[test]
  fn test_marshal_magic_layer_wave_data() {
    let path = "assets/fixtures/magic_layer-wave.px";
    let original_file_data = std::fs::read(path).unwrap();
    let original_file = Artwork::read(&original_file_data).unwrap();

    let mut written_file_data = Vec::new();
    let result = original_file.write(&mut written_file_data);
    assert!(result.is_ok());

    let file = Artwork::read(&written_file_data);
    assert!(file.is_ok());
  }

  fn get_frame_content_by_indices(artwork: &Artwork, i: usize, j: usize) -> &FrameContent {
    let frame_content_id = &artwork.layers[i].frames[j].content_id;

    artwork
      .frame_contents
      .iter()
      .find(|content| &content.id == frame_content_id)
      .unwrap()
  }
}
