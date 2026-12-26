//! The constants of these frameworks. A program reads many of them as it
//! starts, long before it finds out whether the service is there.

const AUTHENTICATION_SERVICES: &[(&str, &str)] = &[
    (
        "_ASAuthorizationErrorDomain",
        "com.apple.AuthenticationServices.AuthorizationError",
    ),
    (
        "_ASAuthorizationPublicKeyCredentialAttestationKindNone",
        "none",
    ),
    (
        "_ASAuthorizationPublicKeyCredentialUserVerificationPreferenceDiscouraged",
        "discouraged",
    ),
    (
        "_ASAuthorizationPublicKeyCredentialUserVerificationPreferencePreferred",
        "preferred",
    ),
    (
        "_ASAuthorizationPublicKeyCredentialUserVerificationPreferenceRequired",
        "required",
    ),
    (
        "_ASWebAuthenticationSessionErrorDomain",
        "com.apple.AuthenticationServices.WebAuthenticationSession",
    ),
];

const CORE_BLUETOOTH: &[(&str, &str)] = &[
    ("_CBAdvertisementDataLocalNameKey", "kCBAdvDataLocalName"),
    (
        "_CBAdvertisementDataManufacturerDataKey",
        "kCBAdvDataManufacturerData",
    ),
    (
        "_CBAdvertisementDataOverflowServiceUUIDsKey",
        "kCBAdvDataHashedServiceUUIDs",
    ),
    (
        "_CBAdvertisementDataServiceDataKey",
        "kCBAdvDataServiceData",
    ),
    (
        "_CBAdvertisementDataServiceUUIDsKey",
        "kCBAdvDataServiceUUIDs",
    ),
    (
        "_CBAdvertisementDataTxPowerLevelKey",
        "kCBAdvDataTxPowerLevel",
    ),
    (
        "_CBCentralManagerScanOptionAllowDuplicatesKey",
        "kCBScanOptionAllowDuplicates",
    ),
];

const CORE_HAPTICS: &[(&str, &str)] = &[
    (
        "_CHHapticDynamicParameterIDHapticIntensityControl",
        "HapticIntensityControl",
    ),
    (
        "_CHHapticDynamicParameterIDHapticSharpnessControl",
        "HapticSharpnessControl",
    ),
    (
        "_CHHapticEventParameterIDHapticIntensity",
        "HapticIntensity",
    ),
    (
        "_CHHapticEventParameterIDHapticSharpness",
        "HapticSharpness",
    ),
    ("_CHHapticEventTypeHapticContinuous", "HapticContinuous"),
];

const CORE_IMAGE: &[(&str, &str)] = &[
    ("_CIDetectorAccuracy", "CIDetectorAccuracy"),
    ("_CIDetectorAccuracyHigh", "CIDetectorAccuracyHigh"),
    ("_CIDetectorAccuracyLow", "CIDetectorAccuracyLow"),
    ("_CIDetectorTypeFace", "CIDetectorTypeFace"),
    ("_CIDetectorTypeText", "CIDetectorTypeText"),
];

const MEDIA_ACCESSIBILITY: &[(&str, &str)] = &[(
    "_kMACaptionAppearanceSettingsChangedNotification",
    "com.apple.mediaaccessibility.captionAppearanceSettingsChanged",
)];

const MEDIA_PLAYER: &[(&str, &str)] = &[
    ("_MPMediaItemPropertyAlbumTitle", "albumTitle"),
    ("_MPMediaItemPropertyArtist", "artist"),
    ("_MPMediaItemPropertyArtwork", "artwork"),
    ("_MPMediaItemPropertyPlaybackDuration", "playbackDuration"),
    ("_MPMediaItemPropertyTitle", "title"),
    (
        "_MPNowPlayingInfoPropertyCurrentPlaybackDate",
        "MPNowPlayingInfoPropertyCurrentPlaybackDate",
    ),
    (
        "_MPNowPlayingInfoPropertyElapsedPlaybackTime",
        "MPNowPlayingInfoPropertyElapsedPlaybackTime",
    ),
    (
        "_MPNowPlayingInfoPropertyPlaybackRate",
        "MPNowPlayingInfoPropertyPlaybackRate",
    ),
];

const NETWORK_EXTENSION: &[(&str, &str)] = &[(
    "_NEVPNStatusDidChangeNotification",
    "com.apple.networkextension.statuschanged",
)];

const OPEN_DIRECTORY: &[(&str, &str)] = &[
    ("_kODAttributeTypeAllAttributes", "dsAttributesAll"),
    (
        "_kODAttributeTypeAltSecurityIdentities",
        "dsAttrTypeStandard:AltSecurityIdentities",
    ),
    (
        "_kODAttributeTypeMetaRecordName",
        "dsAttrTypeStandard:AppleMetaRecordName",
    ),
    (
        "_kODAttributeTypeRecordName",
        "dsAttrTypeStandard:RecordName",
    ),
    ("_kODAttributeTypeStandardOnly", "dsAttributesStandardAll"),
    ("_kODAttributeTypeUniqueID", "dsAttrTypeStandard:UniqueID"),
    ("_kODRecordTypeGroups", "dsRecTypeStandard:Groups"),
    ("_kODRecordTypeUsers", "dsRecTypeStandard:Users"),
];

const SERVICE_MANAGEMENT: &[(&str, &str)] =
    &[("_kSMDomainSystemLaunchd", "kSMDomainSystemLaunchd")];

const USER_NOTIFICATIONS: &[(&str, &str)] = &[
    ("_UNErrorDomain", "UNErrorDomain"),
    ("_UNNotificationAttachmentOptionsTypeHintKey", "typeHint"),
    (
        "_UNNotificationDefaultActionIdentifier",
        "com.apple.UNNotificationDefaultActionIdentifier",
    ),
    (
        "_UNNotificationDismissActionIdentifier",
        "com.apple.UNNotificationDismissActionIdentifier",
    ),
];

const ACCESSIBILITY: &[(&str, &str)] = &[(
    "_AXPrefersNonBlinkingTextInsertionIndicatorDidChangeNotification",
    "com.apple.accessibility.non.blinking.cursor.status",
)];

const SCREEN_CAPTURE_KIT: &[(&str, &str)] = &[
    (
        "_SCStreamFrameInfoBoundingRect",
        "SCStreamUpdateFrameBoundingRect",
    ),
    (
        "_SCStreamFrameInfoContentRect",
        "SCStreamUpdateFrameContentRect",
    ),
    (
        "_SCStreamFrameInfoContentScale",
        "SCStreamUpdateFrameContentScale",
    ),
    (
        "_SCStreamFrameInfoDirtyRects",
        "SCStreamUpdateFrameDirtyRect",
    ),
    (
        "_SCStreamFrameInfoPresenterOverlayContentRect",
        "SCStreamUpdateFramePresenterOverlayContentRect",
    ),
    (
        "_SCStreamFrameInfoScaleFactor",
        "SCStreamUpdateFrameDisplayResolution",
    ),
    ("_SCStreamFrameInfoStatus", "SCStreamUpdateFrameStatus"),
];

const VISION: &[(&str, &str)] = &[
    ("_VNBarcodeSymbologyAztec", "VNBarcodeSymbologyAztec"),
    ("_VNBarcodeSymbologyCode128", "VNBarcodeSymbologyCode128"),
    ("_VNBarcodeSymbologyCode39", "VNBarcodeSymbologyCode39"),
    (
        "_VNBarcodeSymbologyCode39Checksum",
        "VNBarcodeSymbologyCode39Checksum",
    ),
    (
        "_VNBarcodeSymbologyCode39FullASCII",
        "VNBarcodeSymbologyCode39FullASCII",
    ),
    (
        "_VNBarcodeSymbologyCode39FullASCIIChecksum",
        "VNBarcodeSymbologyCode39FullASCIIChecksum",
    ),
    ("_VNBarcodeSymbologyCode93", "VNBarcodeSymbologyCode93"),
    ("_VNBarcodeSymbologyCode93i", "VNBarcodeSymbologyCode93i"),
    (
        "_VNBarcodeSymbologyDataMatrix",
        "VNBarcodeSymbologyDataMatrix",
    ),
    ("_VNBarcodeSymbologyEAN13", "VNBarcodeSymbologyEAN13"),
    ("_VNBarcodeSymbologyEAN8", "VNBarcodeSymbologyEAN8"),
    ("_VNBarcodeSymbologyI2of5", "VNBarcodeSymbologyI2of5"),
    (
        "_VNBarcodeSymbologyI2of5Checksum",
        "VNBarcodeSymbologyI2of5Checksum",
    ),
    ("_VNBarcodeSymbologyITF14", "VNBarcodeSymbologyITF14"),
    ("_VNBarcodeSymbologyPDF417", "VNBarcodeSymbologyPDF417"),
    ("_VNBarcodeSymbologyQR", "VNBarcodeSymbologyQR"),
    ("_VNBarcodeSymbologyUPCE", "VNBarcodeSymbologyUPCE"),
];

/// Each number a framework exports, as the bits its cell holds.
const NUMBERS: &[(&str, &str, u64)] = &[
    (
        "CoreLocation",
        "_kCLLocationAccuracyBest",
        (-1.0_f64).to_bits(),
    ),
    (
        "CoreLocation",
        "_kCLLocationAccuracyHundredMeters",
        100.0_f64.to_bits(),
    ),
    (
        "AVFAudio",
        "_AVSpeechUtteranceDefaultSpeechRate",
        0.5_f32.to_bits() as u64,
    ),
    (
        "AVFAudio",
        "_AVSpeechUtteranceMaximumSpeechRate",
        1.0_f32.to_bits() as u64,
    ),
];

/// The data `framework` exports.
pub fn of(framework: &str) -> Vec<(String, u64)> {
    let strings = match framework {
        "AuthenticationServices" => AUTHENTICATION_SERVICES,
        "CoreBluetooth" => CORE_BLUETOOTH,
        "CoreHaptics" => CORE_HAPTICS,
        "CoreImage" => CORE_IMAGE,
        "MediaAccessibility" => MEDIA_ACCESSIBILITY,
        "MediaPlayer" => MEDIA_PLAYER,
        "NetworkExtension" => NETWORK_EXTENSION,
        "OpenDirectory" => OPEN_DIRECTORY,
        "ServiceManagement" => SERVICE_MANAGEMENT,
        "UserNotifications" => USER_NOTIFICATIONS,
        "Accessibility" => ACCESSIBILITY,
        "ScreenCaptureKit" => SCREEN_CAPTURE_KIT,
        "Vision" => VISION,
        _ => &[],
    };
    let mut out = corefoundation::base::string_globals(strings);
    for &(leaf, symbol, bits) in NUMBERS {
        if leaf == framework {
            let cell = corefoundation::base::global_cell(symbol, bits);
            out.push((symbol.to_string(), cell));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_number_is_exported_by_its_own_framework_alone() {
        let named = |framework| of(framework).into_iter().map(|(name, _)| name);
        assert!(named("CoreLocation").any(|name| name == "_kCLLocationAccuracyBest"));
        assert!(named("Vision").all(|name| name != "_kCLLocationAccuracyBest"));
    }
}
