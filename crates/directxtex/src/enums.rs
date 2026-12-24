use crate::macros;

macros::c_enum! {
    format_type::FORMAT_TYPE(u32) => {
        FORMAT_TYPE_TYPELESS = 0,
        FORMAT_TYPE_FLOAT = 1,
        FORMAT_TYPE_UNORM = 2,
        FORMAT_TYPE_SNORM = 3,
        FORMAT_TYPE_UINT = 4,
        FORMAT_TYPE_SINT = 5,
    }
}

macros::c_bits! {
    cp_flags::CP_FLAGS(u32) => {
        CP_FLAGS_LEGACY_DWORD = 0x1,

        /// Pitch is 16-byte aligned instead of BYTE aligned.
        CP_FLAGS_PARAGRAPH = 0x2,

        /// Pitch is 32-byte aligned instead of BYTE aligned.
        CP_FLAGS_YMM = 0x4,

        /// Pitch is 64-byte aligned instead of BYTE aligned.
        CP_FLAGS_ZMM = 0x8,

        CP_FLAGS_PAGE4K = 0x200,

        /// BC formats with malformed mipchain blocks smaller than 4x4.
        CP_FLAGS_BAD_DXTN_TAILS = 0x1000,

        CP_FLAGS_24BPP = 0x10000,

        CP_FLAGS_16BPP = 0x20000,

        CP_FLAGS_8BPP = 0x40000,
    }

    extra => {
        CP_FLAGS_NONE = CP_FLAGS::empty();
    }
}

macros::c_enum! {
    /// Subset here matches D3D10_RESOURCE_DIMENSION and D3D11_RESOURCE_DIMENSION
    tex_dimension::TEX_DIMENSION(u32) => {
        TEX_DIMENSION_TEXTURE1D = 2,
        TEX_DIMENSION_TEXTURE2D = 3,
        TEX_DIMENSION_TEXTURE3D = 4,
    }
}

macros::c_enum! {
    /// Subset here matches D3D10_RESOURCE_MISC_FLAG and D3D11_RESOURCE_MISC_FLAG
    tex_misc_flag::TEX_MISC_FLAG(u32) => {
        TEX_MISC_TEXTURECUBE = 0x4,
    }
}

macros::c_enum! {
    tex_misc_flag2::TEX_MISC_FLAG2(u32) => {
        TEX_MISC2_ALPHA_MODE_MASK = 0x7,
    }
}

macros::c_enum! {
    /// Matches DDS_ALPHA_MODE, encoded in MISC_FLAGS2
    tex_alpha_mode::TEX_ALPHA_MODE(u32) => {
        TEX_ALPHA_MODE_UNKNOWN = 0,
        TEX_ALPHA_MODE_STRAIGHT = 1,
        TEX_ALPHA_MODE_PREMULTIPLIED = 2,
        TEX_ALPHA_MODE_OPAQUE = 3,
        TEX_ALPHA_MODE_CUSTOM = 4,
    }
}

macros::c_bits! {
    dds_flags::DDS_FLAGS(u32) => {
        DDS_FLAGS_LEGACY_DWORD = 0x1,

        /// Do not expand legacy formats to larger pixel sizes (24 bpp, 3:3:2, A8L8, A4L4, P8, A8P8).
        DDS_FLAGS_NO_LEGACY_EXPANSION = 0x2,

        /// Skip the work-around for the D3DX bug that reversed the 10:10:10:2 color order masks.
        DDS_FLAGS_NO_R10B10G10A2_FIXUP = 0x4,

        /// Convert DXGI 1.1 BGR formats to R8G8B8A8_UNORM to avoid optional WDDM 1.1 formats.
        DDS_FLAGS_FORCE_RGB = 0x8,

        /// Expand 565, 5551 and 4444 to 8888 to avoid optional WDDM 1.2 formats.
        DDS_FLAGS_NO_16BPP = 0x10,

        /// Expand legacy luminance formats (L8, L16, A8L8) by replicating the color channels instead of leaving them packed.
        DDS_FLAGS_EXPAND_LUMINANCE = 0x20,

        DDS_FLAGS_BAD_DXTN_TAILS = 0x40,

        DDS_FLAGS_PERMISSIVE = 0x80,

        DDS_FLAGS_FORCE_DX10_EXT = 0x10000,

        /// DDS_FLAGS_FORCE_DX10_EXT plus miscFlags2 (the result may not load in D3DX10 or D3DX11).
        DDS_FLAGS_FORCE_DX10_EXT_MISC2 = 0x20000,

        /// Always write the legacy header; fails if the format cannot be written that way.
        DDS_FLAGS_FORCE_DX9_LEGACY = 0x40000,

        /// Write BC3_UNORM data as 'RXGB' instead of 'DXT5'.
        DDS_FLAGS_FORCE_DXT5_RXGB = 0x80000,

        DDS_FLAGS_ALLOW_LARGE_FILES = 0x1000000,
    }

    extra => {
        DDS_FLAGS_NONE = DDS_FLAGS::empty();
    }
}

macros::c_bits! {
    tga_flags::TGA_FLAGS(u32) => {
        /// 24bpp files are returned as BGRX, 32bpp files as BGRA.
        TGA_FLAGS_BGR = 0x1,

        /// An all-zero alpha channel is normally treated as opaque. This flag leaves it alone.
        TGA_FLAGS_ALLOW_ALL_ZERO_ALPHA = 0x2,

        TGA_FLAGS_IGNORE_SRGB = 0x10,

        TGA_FLAGS_FORCE_SRGB = 0x20,

        TGA_FLAGS_FORCE_LINEAR = 0x40,

        TGA_FLAGS_DEFAULT_SRGB = 0x80,
    }

    extra => {
        TGA_FLAGS_NONE = TGA_FLAGS::empty();
    }
}

macros::c_bits! {
    tex_filter_flags::TEX_FILTER_FLAGS(u32) => {
        /// Edge handling when filtering: wrap, mirror or clamp (the default). Applies to the WRAP and MIRROR flags for U, V and W.
        TEX_FILTER_WRAP_U = 0x1,
        TEX_FILTER_WRAP_V = 0x2,
        TEX_FILTER_WRAP_W = 0x4,
        TEX_FILTER_MIRROR_U = 0x10,
        TEX_FILTER_MIRROR_V = 0x20,
        TEX_FILTER_MIRROR_W = 0x40,

        TEX_FILTER_SEPARATE_ALPHA = 0x100,

        /// Enable *2 - 1 conversion for unorm<->float and positive-only float formats.
        TEX_FILTER_FLOAT_X2BIAS = 0x200,

        /// When converting RGB(A) to R, the default is grayscale; the RGB_COPY flags copy a specific channel instead.
        /// When converting RGB(A) to RG, the default is RED | GREEN; the flags select the channels.
        TEX_FILTER_RGB_COPY_RED = 0x1000,
        TEX_FILTER_RGB_COPY_GREEN = 0x2000,
        TEX_FILTER_RGB_COPY_BLUE = 0x4000,
        TEX_FILTER_RGB_COPY_ALPHA = 0x8000,

        TEX_FILTER_DITHER = 0x10000,
        TEX_FILTER_DITHER_DIFFUSION = 0x20000,

        /// Filter for any required image resize.
        TEX_FILTER_POINT = 0x100000,
        TEX_FILTER_LINEAR = 0x200000,
        TEX_FILTER_CUBIC = 0x300000,
        TEX_FILTER_BOX = 0x400000,
        /// Equivalent to box filtering for mipmap generation.
        TEX_FILTER_FANT = 0x400000,
        TEX_FILTER_TRIANGLE = 0x500000,

        /// On by default when the input format is sRGB.
        TEX_FILTER_SRGB_IN = 0x1000000,
        /// On by default when the output format is sRGB.
        TEX_FILTER_SRGB_OUT = 0x2000000,

        /// Use the non-WIC path when both are an option.
        TEX_FILTER_FORCE_NON_WIC = 0x10000000,

        TEX_FILTER_FORCE_WIC = 0x20000000,
    }

    extra => {
        TEX_FILTER_DEFAULT = TEX_FILTER_FLAGS::empty();

        TEX_FILTER_WRAP = TEX_FILTER_FLAGS::TEX_FILTER_WRAP_U
            .union(TEX_FILTER_FLAGS::TEX_FILTER_WRAP_V)
            .union(TEX_FILTER_FLAGS::TEX_FILTER_WRAP_W);

        TEX_FILTER_MIRROR = TEX_FILTER_FLAGS::TEX_FILTER_MIRROR_U
            .union(TEX_FILTER_FLAGS::TEX_FILTER_MIRROR_V)
            .union(TEX_FILTER_FLAGS::TEX_FILTER_MIRROR_W);

        TEX_FILTER_SRGB = TEX_FILTER_FLAGS::TEX_FILTER_SRGB_IN
            .union(TEX_FILTER_FLAGS::TEX_FILTER_SRGB_OUT);
    }
}

macros::c_bits! {
    tex_pmalpha_flags::TEX_PMALPHA_FLAGS(u32) => {
        TEX_PMALPHA_IGNORE_SRGB = 0x1,

        /// Convert from premultiplied alpha back to straight alpha.
        TEX_PMALPHA_REVERSE = 0x2,

        TEX_PMALPHA_SRGB_IN = 0x1000000,
        TEX_PMALPHA_SRGB_OUT = 0x2000000,
    }

    extra => {
        TEX_PMALPHA_DEFAULT = TEX_PMALPHA_FLAGS::empty();

        TEX_PMALPHA_SRGB = TEX_PMALPHA_FLAGS::TEX_PMALPHA_SRGB_IN
            .union(TEX_PMALPHA_FLAGS::TEX_PMALPHA_SRGB_OUT);
    }
}

macros::c_bits! {
    tex_compress_flags::TEX_COMPRESS_FLAGS(u32) => {
        TEX_COMPRESS_RGB_DITHER = 0x10000,

        TEX_COMPRESS_A_DITHER = 0x20000,

        TEX_COMPRESS_DITHER = 0x30000,

        /// Uniform color weighting for BC1-3 compression; the default is perceptual weighting.
        TEX_COMPRESS_UNIFORM = 0x40000,

        /// Exhaustive search of BC7 modes 0 and 2, which are skipped by default.
        TEX_COMPRESS_BC7_USE_3SUBSETS = 0x80000,

        /// Minimal modes (usually mode 6) for BC7 compression.
        TEX_COMPRESS_BC7_QUICK = 0x100000,

        TEX_COMPRESS_SRGB_IN = 0x1000000,
        TEX_COMPRESS_SRGB_OUT = 0x2000000,

        /// Compress may use multithreading (off by default).
        TEX_COMPRESS_PARALLEL = 0x10000000,
    }

    extra => {
        TEX_COMPRESS_DEFAULT = TEX_COMPRESS_FLAGS::empty();

        TEX_COMPRESS_SRGB = TEX_COMPRESS_FLAGS::TEX_COMPRESS_SRGB_IN
            .union(TEX_COMPRESS_FLAGS::TEX_COMPRESS_SRGB_OUT);
    }
}

macros::c_bits! {
    cnmap_flags::CNMAP_FLAGS(u32) => {
        /// Channel used when evaluating color for height.
        CNMAP_CHANNEL_RED = 0x1,
        CNMAP_CHANNEL_GREEN = 0x2,
        CNMAP_CHANNEL_BLUE = 0x3,
        CNMAP_CHANNEL_ALPHA = 0x4,
        CNMAP_CHANNEL_LUMINANCE = 0x5,

        /// Mirror scanline references instead of wrapping.
        CNMAP_MIRROR_U = 0x1000,
        CNMAP_MIRROR_V = 0x2000,
        CNMAP_MIRROR = 0x3000,

        CNMAP_INVERT_SIGN = 0x4000,

        /// Compute a crude occlusion term and store it in the alpha channel.
        CNMAP_COMPUTE_OCCLUSION = 0x8000,
    }

    extra => {
        CNMAP_DEFAULT = CNMAP_FLAGS::empty();
    }
}

macros::c_bits! {
    cmse_flags::CMSE_FLAGS(u32) => {
        CMSE_IMAGE1_SRGB = 0x1,
        CMSE_IMAGE2_SRGB = 0x2,

        CMSE_IGNORE_RED = 0x10,
        CMSE_IGNORE_GREEN = 0x20,
        CMSE_IGNORE_BLUE = 0x40,
        CMSE_IGNORE_ALPHA = 0x80,

        /// Image is scaled and biased before comparison (UNORM to SNORM).
        CMSE_IMAGE1_X2_BIAS = 0x100,
        CMSE_IMAGE2_X2_BIAS = 0x200,
    }

    extra => {
        CMSE_DEFAULT = CMSE_FLAGS::empty();
    }
}
