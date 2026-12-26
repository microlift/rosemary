#![allow(non_snake_case)]

use crate::constants::{kVTCouldNotFindVideoDecoderErr, kVTVideoDecoderMalfunctionErr};
use crate::types::{OSStatus, VTDecodeFrameFlags, VTDecodeInfoFlags, VTDecompressionSessionRef};
use corefoundation::{api::CFAllocatorRef, collections::CFDictionaryRef};
use coremedia::format_description::CMVideoFormatDescriptionRef;
use coremedia::sample_buffer::CMSampleBufferRef;

pub(crate) const KEYS: &[(&str, &str)] = &[
    (
        "_kVTCompressionPropertyKey_CalculateMeanSquaredError",
        "CalculateMeanSquaredError",
    ),
    ("_kVTSampleAttachmentKey_QualityMetrics", "QualityMetrics"),
    (
        "_kVTSampleAttachmentQualityMetricsKey_ChromaBlueMeanSquaredError",
        "ChromaBlueMeanSquaredError",
    ),
    (
        "_kVTSampleAttachmentQualityMetricsKey_ChromaRedMeanSquaredError",
        "ChromaRedMeanSquaredError",
    ),
    (
        "_kVTSampleAttachmentQualityMetricsKey_LumaMeanSquaredError",
        "LumaMeanSquaredError",
    ),
    (
        "_kVTCompressionPropertyKey_AllowFrameReordering",
        "AllowFrameReordering",
    ),
    (
        "_kVTCompressionPropertyKey_AverageBitRate",
        "AverageBitRate",
    ),
    (
        "_kVTCompressionPropertyKey_MaxKeyFrameInterval",
        "MaxKeyFrameInterval",
    ),
    ("_kVTCompressionPropertyKey_RealTime", "RealTime"),
    (
        "_kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder",
        "UsingHardwareAcceleratedVideoEncoder",
    ),
    ("_kVTDecompressionPropertyKey_RealTime", "RealTime"),
    (
        "_kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder",
        "UsingHardwareAcceleratedVideoDecoder",
    ),
    (
        "_kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder",
        "EnableHardwareAcceleratedVideoDecoder",
    ),
    (
        "_kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder",
        "RequireHardwareAcceleratedVideoDecoder",
    ),
    ("_kVTVideoEncoderList_CodecType", "CodecType"),
    // Encoder properties and profiles.
    (
        "_kVTCompressionPropertyKey_BaseLayerFrameRateFraction",
        "BaseLayerFrameRateFraction",
    ),
    (
        "_kVTCompressionPropertyKey_ColorPrimaries",
        "ColorPrimaries",
    ),
    (
        "_kVTCompressionPropertyKey_ContentLightLevelInfo",
        "ContentLightLevelInfo",
    ),
    ("_kVTCompressionPropertyKey_EncoderID", "EncoderID"),
    (
        "_kVTCompressionPropertyKey_ExpectedFrameRate",
        "ExpectedFrameRate",
    ),
    (
        "_kVTCompressionPropertyKey_HDRMetadataInsertionMode",
        "HDRMetadataInsertionMode",
    ),
    (
        "_kVTCompressionPropertyKey_MasteringDisplayColorVolume",
        "MasteringDisplayColorVolume",
    ),
    (
        "_kVTCompressionPropertyKey_MaxFrameDelayCount",
        "MaxFrameDelayCount",
    ),
    (
        "_kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration",
        "MaxKeyFrameIntervalDuration",
    ),
    (
        "_kVTCompressionPropertyKey_OutputBitDepth",
        "OutputBitDepth",
    ),
    (
        "_kVTCompressionPropertyKey_PixelTransferProperties",
        "PixelTransferProperties",
    ),
    ("_kVTCompressionPropertyKey_ProfileLevel", "ProfileLevel"),
    (
        "_kVTCompressionPropertyKey_ReferenceBufferCount",
        "ReferenceBufferCount",
    ),
    (
        "_kVTCompressionPropertyKey_TransferFunction",
        "TransferFunction",
    ),
    ("_kVTCompressionPropertyKey_YCbCrMatrix", "YCbCrMatrix"),
    ("_kVTEncodeFrameOptionKey_BaseFrameQP", "BaseFrameQP"),
    (
        "_kVTEncodeFrameOptionKey_ForceKeyFrame",
        "EncoderForceKeyframe",
    ),
    (
        "_kVTHDRMetadataInsertionMode_Auto",
        "HDRMetadataInsertionMode_Auto",
    ),
    ("_kVTPixelTransferPropertyKey_ScalingMode", "ScalingMode"),
    (
        "_kVTProfileLevel_H264_Baseline_AutoLevel",
        "H264_Baseline_AutoLevel",
    ),
    (
        "_kVTProfileLevel_H264_High_AutoLevel",
        "H264_High_AutoLevel",
    ),
    (
        "_kVTProfileLevel_H264_Main_AutoLevel",
        "H264_Main_AutoLevel",
    ),
    (
        "_kVTProfileLevel_HEVC_Main10_AutoLevel",
        "HEVC_Main10_AutoLevel",
    ),
    (
        "_kVTProfileLevel_HEVC_Main42210_AutoLevel",
        "HEVC_Main42210_AutoLevel",
    ),
    (
        "_kVTProfileLevel_HEVC_Main_AutoLevel",
        "HEVC_Main_AutoLevel",
    ),
    (
        "_kVTScalingMode_CropSourceToCleanAperture",
        "CropSourceToCleanAperture",
    ),
    ("_kVTVideoEncoderList_EncoderID", "EncoderID"),
    (
        "_kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder",
        "EnableHardwareAcceleratedVideoEncoder",
    ),
    (
        "_kVTVideoEncoderSpecification_EnableLowLatencyRateControl",
        "EnableLowLatencyRateControl",
    ),
    ("_kVTVideoEncoderSpecification_EncoderID", "EncoderID"),
    (
        "_kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder",
        "RequireHardwareAcceleratedVideoEncoder",
    ),
];

#[repr(C)]
pub struct VTDecompressionOutputCallbackRecord {
    pub decompression_output_callback: Option<unsafe extern "C" fn()>,
    pub decompression_output_ref_con: *mut std::ffi::c_void,
}

pub unsafe extern "C" fn VTDecompressionSessionCreate(
    _allocator: CFAllocatorRef,
    _videoFormatDescription: CMVideoFormatDescriptionRef,
    _videoDecoderSpecification: CFDictionaryRef,
    _destinationImageBufferAttributes: CFDictionaryRef,
    _outputCallback: *const VTDecompressionOutputCallbackRecord,
    _decompressionSessionOut: *mut VTDecompressionSessionRef,
) -> OSStatus {
    kVTCouldNotFindVideoDecoderErr
}

pub unsafe extern "C" fn VTDecompressionSessionDecodeFrame(
    _session: VTDecompressionSessionRef,
    _sampleBuffer: CMSampleBufferRef,
    _decodeFlags: VTDecodeFrameFlags,
    _sourceFrameRefCon: *mut std::ffi::c_void,
    _infoFlagsOut: *mut VTDecodeInfoFlags,
) -> OSStatus {
    kVTVideoDecoderMalfunctionErr
}

pub unsafe extern "C" fn VTDecompressionSessionInvalidate(_session: VTDecompressionSessionRef) {}

pub unsafe extern "C" fn VTDecompressionSessionWaitForAsynchronousFrames(
    _session: VTDecompressionSessionRef,
) -> OSStatus {
    kVTVideoDecoderMalfunctionErr
}

pub unsafe extern "C" fn VTDecompressionSessionCanAcceptFormatDescription(
    _session: VTDecompressionSessionRef,
    _newFormatDescription: CMVideoFormatDescriptionRef,
) -> bool {
    false
}

exports::exports! {
    functions {
        "VTDecompressionSessionCreate" => VTDecompressionSessionCreate,
        "VTDecompressionSessionDecodeFrame" => VTDecompressionSessionDecodeFrame,
        "VTDecompressionSessionInvalidate" => VTDecompressionSessionInvalidate,
        "VTDecompressionSessionWaitForAsynchronousFrames" => VTDecompressionSessionWaitForAsynchronousFrames,
        "VTDecompressionSessionCanAcceptFormatDescription" => VTDecompressionSessionCanAcceptFormatDescription,
    }
}
