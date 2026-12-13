#import <Foundation/Foundation.h>
#import <CoreAudio/CoreAudio.h>
#import <CoreAudio/AudioHardwareTapping.h>
#import <CoreAudio/CATapDescription.h>
#import <AudioToolbox/AudioToolbox.h>
#import <AVFoundation/AVFoundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <CoreMedia/CoreMedia.h>
#import <AppKit/AppKit.h>
#include <errno.h>
#include <mach/mach_time.h>
#include <pthread.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/event.h>
#include <sys/sysctl.h>
#include <unistd.h>

typedef struct {
    uint32_t object_id;
    uint32_t pid;
    uint32_t running_output;
    char bundle_id[256];
} CspaMacProcessObject;

typedef struct {
    uint32_t object_id;
    uint32_t pid;
} CspaMacProcessObjectLite;

typedef struct {
    uint32_t object_id;
    uint32_t is_default;
    uint32_t nominal_rate_hz;
    uint32_t channels;
    char uid[256];
    char name[256];
} CspaMacOutputDevice;

typedef struct {
    uint32_t object_id;
    uint32_t is_default;
    uint32_t nominal_rate_hz;
    uint32_t channels;
    uint32_t transport_type;
    char uid[256];
    char name[256];
} CspaMacInputDevice;

typedef struct {
    uint32_t pid;
    char bundle_id[256];
    char app_name[256];
} CspaMacSckApp;

typedef struct {
    uint32_t pid;
    char bundle_id[256];
    char app_name[256];
    char exe_path[1024];
} CspaMacRunningApp;

typedef void (*CspaAudioPacketCallback)(
    void *user_data,
    uint32_t num_buffers,
    const float *const *buffer_ptrs,
    const uint32_t *buffer_channels,
    uint32_t frames,
    uint64_t timestamp_ns,
    uint32_t timestamp_valid
);

static OSStatus cspa_get_prop(AudioObjectID obj, AudioObjectPropertySelector sel,
                              AudioObjectPropertyScope scope, UInt32 *size, void *data) {
    AudioObjectPropertyAddress addr = {sel, scope, kAudioObjectPropertyElementMain};
    return AudioObjectGetPropertyData(obj, &addr, 0, NULL, size, data);
}

static uint64_t cspa_host_ticks_to_ns(uint64_t ticks) {
    static mach_timebase_info_data_t info = {0, 0};
    if (info.denom == 0) {
        mach_timebase_info(&info);
    }
    if (info.denom == 0) return ticks;
    __uint128_t scaled = ((__uint128_t)ticks * (__uint128_t)info.numer) / (__uint128_t)info.denom;
    return (uint64_t)scaled;
}

void cspa_mac_os_version(uint32_t *major_out, uint32_t *minor_out, uint32_t *patch_out) {
    char buf[64] = {0};
    size_t len = sizeof(buf) - 1;
    if (sysctlbyname("kern.osproductversion", buf, &len, NULL, 0) == 0 && buf[0] != '\0') {
        char *end1 = NULL;
        unsigned long maj = strtoul(buf, &end1, 10);
        if (end1 && end1 != buf) {
            unsigned long min_v = 0;
            unsigned long pat_v = 0;
            if (*end1 == '.') {
                char *end2 = NULL;
                min_v = strtoul(end1 + 1, &end2, 10);
                if (end2 && *end2 == '.') {
                    pat_v = strtoul(end2 + 1, NULL, 10);
                }
            }
            if (major_out) *major_out = (uint32_t)maj;
            if (minor_out) *minor_out = (uint32_t)min_v;
            if (patch_out) *patch_out = (uint32_t)pat_v;
            return;
        }
    }
    @autoreleasepool {
        NSOperatingSystemVersion ver = NSProcessInfo.processInfo.operatingSystemVersion;
        if (major_out) *major_out = (uint32_t)ver.majorVersion;
        if (minor_out) *minor_out = (uint32_t)ver.minorVersion;
        if (patch_out) *patch_out = (uint32_t)ver.patchVersion;
    }
}

int cspa_mac_sck_preflight(void) {
    return CGPreflightScreenCaptureAccess() ? 1 : 0;
}

int cspa_mac_microphone_auth_status(void) {
    @autoreleasepool {
        return (int)[AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio];
    }
}

static bool cspa_wait_sema(dispatch_semaphore_t signal, double seconds) {
    if (seconds <= 0.0) {
        return dispatch_semaphore_wait(signal, DISPATCH_TIME_NOW) == 0;
    }
    int64_t delta_ns = (seconds >= 3600.0)
        ? (3600LL * 1000000000LL)
        : (int64_t)(seconds * 1000000000.0);
    if (delta_ns < 1) delta_ns = 1;
    dispatch_time_t deadline = dispatch_time(DISPATCH_TIME_NOW, delta_ns);
    return dispatch_semaphore_wait(signal, deadline) == 0;
}

int cspa_mac_is_interactive_gui_session(void) {
    const char *ssh_conn = getenv("SSH_CONNECTION");
    const char *ssh_tty = getenv("SSH_TTY");
    const char *no_prompt = getenv("CSPA_DISABLE_TCC_PROMPT");
    if ((ssh_conn && ssh_conn[0] != '\0') ||
        (ssh_tty && ssh_tty[0] != '\0') ||
        (no_prompt && no_prompt[0] != '\0')) {
        return 0;
    }
    CFDictionaryRef session = CGSessionCopyCurrentDictionary();
    if (!session) {
        return 0;
    }
    int on_console = 1;
    CFBooleanRef console_val = (CFBooleanRef)CFDictionaryGetValue(session, kCGSessionOnConsoleKey);
    if (console_val && CFGetTypeID(console_val) == CFBooleanGetTypeID()) {
        on_console = CFBooleanGetValue(console_val) ? 1 : 0;
    }
    CFRelease(session);
    return on_console;
}

int cspa_mac_bundle_missing_usage_description(const char *plist_key) {
    @autoreleasepool {
        if (!plist_key || plist_key[0] == '\0') return 0;
        NSBundle *bundle = [NSBundle mainBundle];
        if (!bundle) return 0;
        NSString *bundle_path = bundle.bundlePath;
        NSString *bundle_id = bundle.bundleIdentifier;
        if (!bundle_id || bundle_id.length == 0 || !bundle_path || ![bundle_path hasSuffix:@".app"]) {
            return 0;
        }
        NSString *key_str = [NSString stringWithUTF8String:plist_key];
        if (!key_str) return 0;
        id val = [bundle objectForInfoDictionaryKey:key_str];
        if (!val) return 1;
        if ([val isKindOfClass:[NSString class]] && ((NSString *)val).length == 0) {
            return 1;
        }
        return 0;
    }
}

int cspa_mac_request_microphone_access(double timeout_sec) {
    @autoreleasepool {
        if (cspa_mac_bundle_missing_usage_description("NSMicrophoneUsageDescription")) {
            return 1;
        }
        AVAuthorizationStatus cur = [AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio];
        if (cur != AVAuthorizationStatusNotDetermined) {
            return (int)cur;
        }
        if (!cspa_mac_is_interactive_gui_session()) {
            return 0;
        }
        double wait_s = (timeout_sec > 0.05 && timeout_sec <= 120.0) ? timeout_sec : 10.0;
        dispatch_semaphore_t sema = dispatch_semaphore_create(0);
        __block BOOL granted_val = NO;
        [AVCaptureDevice requestAccessForMediaType:AVMediaTypeAudio completionHandler:^(BOOL granted) {
            granted_val = granted;
            dispatch_semaphore_signal(sema);
        }];
        if (!cspa_wait_sema(sema, wait_s)) {
            return (int)[AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio];
        }
        return granted_val ? 3 : 2;
    }
}

int cspa_mac_sck_request_access(void) {
    @autoreleasepool {
        if (CGPreflightScreenCaptureAccess()) {
            return 1;
        }
        if (!cspa_mac_is_interactive_gui_session()) {
            return 0;
        }
        return CGRequestScreenCaptureAccess() ? 1 : 0;
    }
}

static bool cspa_is_tcc_denied_osstatus(OSStatus st) {
    /* 'wat?' (0x7761743F = 2003332927) and '!hog' (kAudioDevicePermissionsError = 0x21686F67 = 560492391) */
    return st == (OSStatus)0x7761743F || st == (OSStatus)0x21686F67;
}

int cspa_mac_system_audio_tap_preflight(void) {
    @autoreleasepool {
        if (cspa_mac_bundle_missing_usage_description("NSAudioCaptureUsageDescription")) {
            return -2;
        }
        if (@available(macOS 14.2, *)) {
            AudioObjectID objs[64];
            UInt32 size = sizeof(objs);
            OSStatus st = cspa_get_prop(kAudioObjectSystemObject, kAudioHardwarePropertyProcessObjectList,
                                        kAudioObjectPropertyScopeGlobal, &size, objs);
            if (cspa_is_tcc_denied_osstatus(st)) {
                return 2;
            }
            if (st == noErr) {
                uint32_t total = size / sizeof(AudioObjectID);
                if (total > 0) {
                    pid_t pid = 0;
                    UInt32 pid_size = sizeof(pid);
                    OSStatus pid_st = cspa_get_prop(objs[0], kAudioProcessPropertyPID,
                                                    kAudioObjectPropertyScopeGlobal, &pid_size, &pid);
                    if (cspa_is_tcc_denied_osstatus(pid_st)) {
                        return 2;
                    }
                }
            }
            return 0;
        }
        return -2;
    }
}

int cspa_mac_request_system_audio_tap(void) {
    @autoreleasepool {
        int pre = cspa_mac_system_audio_tap_preflight();
        if (pre == 2 || pre == -2) {
            return pre;
        }
        if (!cspa_mac_is_interactive_gui_session()) {
            return pre;
        }
        if (@available(macOS 14.2, *)) {
            CATapDescription *desc = [[CATapDescription alloc] initStereoGlobalTapButExcludeProcesses:@[]];
            if (!desc) return 0;
            desc.name = @"CSPA Permission Probe";
            desc.privateTap = YES;
            desc.muteBehavior = CATapUnmuted;

            AudioObjectID tap = 0;
            OSStatus st = AudioHardwareCreateProcessTap(desc, &tap);
            if (cspa_is_tcc_denied_osstatus(st)) {
                return 2;
            }
            if (st != noErr || tap == 0) {
                return 0;
            }
            AudioObjectPropertyAddress addr = {
                kAudioTapPropertyDescription,
                kAudioObjectPropertyScopeGlobal,
                kAudioObjectPropertyElementMain
            };
            OSStatus set_st = AudioObjectSetPropertyData(tap, &addr, 0, NULL, sizeof(desc), &desc);
            AudioHardwareDestroyProcessTap(tap);
            if (cspa_is_tcc_denied_osstatus(set_st)) {
                return 2;
            }
            return (set_st == noErr) ? 3 : 0;
        }
        return -2;
    }
}

int cspa_mac_open_privacy_settings(int kind_code) {
    @autoreleasepool {
        if (!cspa_mac_is_interactive_gui_session()) {
            return 0;
        }
        NSString *url_str = nil;
        switch (kind_code) {
            case 0:
                url_str = @"x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone";
                break;
            case 1:
                url_str = @"x-apple.systempreferences:com.apple.preference.security?Privacy_AudioCapture";
                break;
            case 2:
                url_str = @"x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture";
                break;
            default:
                return 0;
        }
        NSURL *url = [NSURL URLWithString:url_str];
        if (!url) return 0;
        return [[NSWorkspace sharedWorkspace] openURL:url] ? 1 : 0;
    }
}

static uint32_t cspa_count_scope_channels(AudioObjectID dev, AudioObjectPropertyScope scope) {
    AudioObjectPropertyAddress addr = {
        kAudioDevicePropertyStreamConfiguration,
        scope,
        kAudioObjectPropertyElementMain
    };
    UInt32 size = 0;
    if (AudioObjectGetPropertyDataSize(dev, &addr, 0, NULL, &size) != noErr || size < sizeof(UInt32)) {
        return 0;
    }
    AudioBufferList *abl = (AudioBufferList *)calloc(1, size);
    if (!abl) return 0;
    uint32_t total = 0;
    if (AudioObjectGetPropertyData(dev, &addr, 0, NULL, &size, abl) == noErr) {
        for (UInt32 i = 0; i < abl->mNumberBuffers; ++i) {
            total += abl->mBuffers[i].mNumberChannels;
        }
    }
    free(abl);
    return total;
}

static bool cspa_is_private_or_hidden_device(AudioObjectID dev, NSString *uid_str) {
    if (!uid_str || uid_str.length == 0) return true;
    if ([uid_str hasPrefix:@"CADefaultDeviceAggregate"] ||
        [uid_str hasPrefix:@"com.apple.audio.CoreAudioTap"] ||
        [uid_str hasPrefix:@"cspa-private-agg-"]) {
        return true;
    }
    UInt32 hidden = 0;
    UInt32 hsz = sizeof(hidden);
    if (cspa_get_prop(dev, kAudioDevicePropertyIsHidden, kAudioObjectPropertyScopeGlobal, &hsz, &hidden) == noErr && hidden != 0) {
        return true;
    }
    return false;
}

int cspa_mac_list_process_pids(CspaMacProcessObjectLite *out_buf, uint32_t max_items, uint32_t *out_count) {
    if (!out_buf || !out_count || max_items == 0) return -1;
    *out_count = 0;
    AudioObjectID objs[512];
    UInt32 size = sizeof(objs);
    OSStatus st = cspa_get_prop(kAudioObjectSystemObject, kAudioHardwarePropertyProcessObjectList,
                                kAudioObjectPropertyScopeGlobal, &size, objs);
    if (cspa_is_tcc_denied_osstatus(st)) return -13;
    if (st != noErr) return (int)st;
    uint32_t total = size / sizeof(AudioObjectID);
    uint32_t written = 0;
    for (uint32_t i = 0; i < total && written < max_items; ++i) {
        AudioObjectID obj = objs[i];
        pid_t pid = 0;
        UInt32 pid_size = sizeof(pid);
        OSStatus pid_st = cspa_get_prop(obj, kAudioProcessPropertyPID, kAudioObjectPropertyScopeGlobal, &pid_size, &pid);
        if (cspa_is_tcc_denied_osstatus(pid_st)) return -13;
        if (pid_st != noErr || pid <= 0) {
            continue;
        }
        out_buf[written].object_id = (uint32_t)obj;
        out_buf[written].pid = (uint32_t)pid;
        written++;
    }
    *out_count = written;
    return 0;
}

int cspa_mac_list_process_objects(CspaMacProcessObject *out_buf, uint32_t max_items, uint32_t *out_count) {
    @autoreleasepool {
        if (!out_buf || !out_count || max_items == 0) return -1;
        *out_count = 0;
        AudioObjectID objs[512];
        UInt32 size = sizeof(objs);
        OSStatus st = cspa_get_prop(kAudioObjectSystemObject, kAudioHardwarePropertyProcessObjectList,
                                    kAudioObjectPropertyScopeGlobal, &size, objs);
        if (st != noErr) return (int)st;
        uint32_t total = size / sizeof(AudioObjectID);
        uint32_t written = 0;
        for (uint32_t i = 0; i < total && written < max_items; ++i) {
            AudioObjectID obj = objs[i];
            pid_t pid = 0;
            UInt32 pid_size = sizeof(pid);
            if (cspa_get_prop(obj, kAudioProcessPropertyPID, kAudioObjectPropertyScopeGlobal, &pid_size, &pid) != noErr || pid <= 0) {
                continue;
            }
            UInt32 running = 0;
            UInt32 run_size = sizeof(running);
            if (cspa_get_prop(obj, kAudioProcessPropertyIsRunningOutput, kAudioObjectPropertyScopeGlobal, &run_size, &running) != noErr) {
                running = 0;
            }
            CspaMacProcessObject *dst = &out_buf[written++];
            memset(dst, 0, sizeof(*dst));
            dst->object_id = (uint32_t)obj;
            dst->pid = (uint32_t)pid;
            dst->running_output = running ? 1u : 0u;
            CFStringRef bundle_ref = NULL;
            UInt32 bsize = sizeof(bundle_ref);
            if (cspa_get_prop(obj, kAudioProcessPropertyBundleID, kAudioObjectPropertyScopeGlobal, &bsize, &bundle_ref) == noErr && bundle_ref) {
                NSString *bstr = (__bridge_transfer NSString *)bundle_ref;
                const char *utf8 = bstr.UTF8String;
                if (utf8) {
                    strncpy(dst->bundle_id, utf8, sizeof(dst->bundle_id) - 1);
                }
            }
        }
        *out_count = written;
        return 0;
    }
}

int cspa_mac_translate_pid_to_process_object(uint32_t pid, uint32_t *out_object_id) {
    if (!out_object_id || pid == 0) return -1;
    *out_object_id = 0;
    pid_t target_pid = (pid_t)pid;
    AudioObjectID obj = 0;
    UInt32 size = sizeof(obj);
    AudioObjectPropertyAddress addr = {
        kAudioHardwarePropertyTranslatePIDToProcessObject,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    OSStatus st = AudioObjectGetPropertyData(kAudioObjectSystemObject, &addr,
                                             sizeof(target_pid), &target_pid, &size, &obj);
    if (st != noErr || obj == 0) return -2;
    *out_object_id = (uint32_t)obj;
    return 0;
}

int cspa_mac_list_output_devices(CspaMacOutputDevice *out_buf, uint32_t max_items, uint32_t *out_count) {
    @autoreleasepool {
        if (!out_buf || !out_count || max_items == 0) return -1;
        *out_count = 0;
        AudioObjectID default_dev = 0;
        UInt32 def_size = sizeof(default_dev);
        cspa_get_prop(kAudioObjectSystemObject, kAudioHardwarePropertyDefaultOutputDevice,
                      kAudioObjectPropertyScopeGlobal, &def_size, &default_dev);

        AudioObjectID devs[128];
        UInt32 size = sizeof(devs);
        OSStatus st = cspa_get_prop(kAudioObjectSystemObject, kAudioHardwarePropertyDevices,
                                    kAudioObjectPropertyScopeGlobal, &size, devs);
        if (st != noErr) return (int)st;
        uint32_t total = size / sizeof(AudioObjectID);
        uint32_t written = 0;
        for (uint32_t i = 0; i < total && written < max_items; ++i) {
            AudioObjectID dev = devs[i];
            uint32_t out_ch = cspa_count_scope_channels(dev, kAudioObjectPropertyScopeOutput);
            if (out_ch == 0) {
                continue;
            }
            CFStringRef uid_ref = NULL;
            UInt32 uid_size = sizeof(uid_ref);
            if (cspa_get_prop(dev, kAudioDevicePropertyDeviceUID, kAudioObjectPropertyScopeGlobal, &uid_size, &uid_ref) != noErr || !uid_ref) {
                continue;
            }
            NSString *uid_str = (__bridge_transfer NSString *)uid_ref;
            if (cspa_is_private_or_hidden_device(dev, uid_str)) {
                continue;
            }
            CFStringRef name_ref = NULL;
            UInt32 name_size = sizeof(name_ref);
            NSString *name_str = uid_str;
            if (cspa_get_prop(dev, kAudioObjectPropertyName, kAudioObjectPropertyScopeGlobal, &name_size, &name_ref) == noErr && name_ref) {
                name_str = (__bridge_transfer NSString *)name_ref;
            }
            Float64 rate = 48000.0;
            UInt32 rate_size = sizeof(rate);
            cspa_get_prop(dev, kAudioDevicePropertyNominalSampleRate, kAudioObjectPropertyScopeGlobal, &rate_size, &rate);

            CspaMacOutputDevice *dst = &out_buf[written++];
            memset(dst, 0, sizeof(*dst));
            dst->object_id = (uint32_t)dev;
            dst->is_default = (dev == default_dev) ? 1u : 0u;
            dst->nominal_rate_hz = (uint32_t)(rate > 0.0 ? rate : 48000.0);
            dst->channels = out_ch;
            if (uid_str.UTF8String) strncpy(dst->uid, uid_str.UTF8String, sizeof(dst->uid) - 1);
            if (name_str.UTF8String) strncpy(dst->name, name_str.UTF8String, sizeof(dst->name) - 1);
        }
        *out_count = written;
        return 0;
    }
}

int cspa_mac_list_input_devices(CspaMacInputDevice *out_buf, uint32_t max_items, uint32_t *out_count) {
    @autoreleasepool {
        if (!out_buf || !out_count || max_items == 0) return -1;
        *out_count = 0;
        AudioObjectID default_dev = 0;
        UInt32 def_size = sizeof(default_dev);
        cspa_get_prop(kAudioObjectSystemObject, kAudioHardwarePropertyDefaultInputDevice,
                      kAudioObjectPropertyScopeGlobal, &def_size, &default_dev);

        AudioObjectID devs[128];
        UInt32 size = sizeof(devs);
        OSStatus st = cspa_get_prop(kAudioObjectSystemObject, kAudioHardwarePropertyDevices,
                                    kAudioObjectPropertyScopeGlobal, &size, devs);
        if (st != noErr) return (int)st;
        uint32_t total = size / sizeof(AudioObjectID);
        uint32_t written = 0;
        for (uint32_t i = 0; i < total && written < max_items; ++i) {
            AudioObjectID dev = devs[i];
            uint32_t in_ch = cspa_count_scope_channels(dev, kAudioObjectPropertyScopeInput);
            if (in_ch == 0) {
                continue;
            }
            CFStringRef uid_ref = NULL;
            UInt32 uid_size = sizeof(uid_ref);
            if (cspa_get_prop(dev, kAudioDevicePropertyDeviceUID, kAudioObjectPropertyScopeGlobal, &uid_size, &uid_ref) != noErr || !uid_ref) {
                continue;
            }
            NSString *uid_str = (__bridge_transfer NSString *)uid_ref;
            if (cspa_is_private_or_hidden_device(dev, uid_str)) {
                continue;
            }
            CFStringRef name_ref = NULL;
            UInt32 name_size = sizeof(name_ref);
            NSString *name_str = uid_str;
            if (cspa_get_prop(dev, kAudioObjectPropertyName, kAudioObjectPropertyScopeGlobal, &name_size, &name_ref) == noErr && name_ref) {
                name_str = (__bridge_transfer NSString *)name_ref;
            }
            Float64 rate = 48000.0;
            UInt32 rate_size = sizeof(rate);
            cspa_get_prop(dev, kAudioDevicePropertyNominalSampleRate, kAudioObjectPropertyScopeGlobal, &rate_size, &rate);
            AudioStreamBasicDescription sfmt = {0};
            UInt32 fsz = sizeof(sfmt);
            if (cspa_get_prop(dev, kAudioDevicePropertyStreamFormat, kAudioObjectPropertyScopeInput, &fsz, &sfmt) == noErr && sfmt.mSampleRate > 0.0) {
                rate = sfmt.mSampleRate;
                if (sfmt.mChannelsPerFrame > 0) {
                    in_ch = (uint32_t)sfmt.mChannelsPerFrame;
                }
            }
            UInt32 transport = 0;
            UInt32 tsz = sizeof(transport);
            cspa_get_prop(dev, kAudioDevicePropertyTransportType, kAudioObjectPropertyScopeGlobal, &tsz, &transport);

            CspaMacInputDevice *dst = &out_buf[written++];
            memset(dst, 0, sizeof(*dst));
            dst->object_id = (uint32_t)dev;
            dst->is_default = (dev == default_dev) ? 1u : 0u;
            dst->nominal_rate_hz = (uint32_t)(rate > 0.0 ? rate : 48000.0);
            dst->channels = in_ch;
            dst->transport_type = (uint32_t)transport;
            if (uid_str.UTF8String) strncpy(dst->uid, uid_str.UTF8String, sizeof(dst->uid) - 1);
            if (name_str.UTF8String) strncpy(dst->name, name_str.UTF8String, sizeof(dst->name) - 1);
        }
        *out_count = written;
        return 0;
    }
}

static AudioObjectID cspa_translate_uid_to_device(NSString *target_uid) {
    if (!target_uid || target_uid.length == 0) return 0;
    CFStringRef uid_cf = (__bridge CFStringRef)target_uid;
    AudioObjectID dev = 0;
    AudioValueTranslation trans = {
        (void *)&uid_cf,
        (UInt32)sizeof(CFStringRef),
        &dev,
        (UInt32)sizeof(AudioObjectID)
    };
    UInt32 tsz = sizeof(trans);
    if (cspa_get_prop(kAudioObjectSystemObject, kAudioHardwarePropertyTranslateUIDToDevice,
                      kAudioObjectPropertyScopeGlobal, &tsz, &trans) == noErr && dev != 0) {
        return dev;
    }

    AudioObjectPropertyAddress devs_addr = {
        kAudioHardwarePropertyDevices,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    UInt32 size = 0;
    if (AudioObjectGetPropertyDataSize(kAudioObjectSystemObject, &devs_addr, 0, NULL, &size) != noErr ||
        size < sizeof(AudioObjectID)) {
        return 0;
    }
    AudioObjectID *devs = (AudioObjectID *)calloc(1, size);
    if (!devs) return 0;
    AudioObjectID found = 0;
    if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &devs_addr, 0, NULL, &size, devs) == noErr) {
        uint32_t total = size / sizeof(AudioObjectID);
        for (uint32_t i = 0; i < total; ++i) {
            CFStringRef cand_ref = NULL;
            UInt32 usz = sizeof(cand_ref);
            if (cspa_get_prop(devs[i], kAudioDevicePropertyDeviceUID,
                              kAudioObjectPropertyScopeGlobal, &usz, &cand_ref) != noErr || !cand_ref) {
                continue;
            }
            NSString *cand_str = (__bridge_transfer NSString *)cand_ref;
            if ([cand_str isEqualToString:target_uid]) {
                found = devs[i];
                break;
            }
        }
    }
    free(devs);
    return found;
}

int cspa_mac_copy_default_device_uid(int is_input, char *out_uid, uint32_t uid_cap) {
    @autoreleasepool {
        if (!out_uid || uid_cap == 0) return -1;
        out_uid[0] = '\0';
        AudioObjectPropertySelector sel = is_input
            ? kAudioHardwarePropertyDefaultInputDevice
            : kAudioHardwarePropertyDefaultOutputDevice;
        AudioObjectPropertyScope scope = is_input
            ? kAudioObjectPropertyScopeInput
            : kAudioObjectPropertyScopeOutput;

        AudioObjectID def_dev = 0;
        UInt32 dsz = sizeof(def_dev);
        if (cspa_get_prop(kAudioObjectSystemObject, sel, kAudioObjectPropertyScopeGlobal, &dsz, &def_dev) == noErr && def_dev != 0) {
            uint32_t ch = cspa_count_scope_channels(def_dev, scope);
            if (ch > 0) {
                CFStringRef uid_ref = NULL;
                UInt32 usz = sizeof(uid_ref);
                if (cspa_get_prop(def_dev, kAudioDevicePropertyDeviceUID, kAudioObjectPropertyScopeGlobal, &usz, &uid_ref) == noErr && uid_ref) {
                    NSString *uid_str = (__bridge_transfer NSString *)uid_ref;
                    if (!cspa_is_private_or_hidden_device(def_dev, uid_str) && uid_str.UTF8String) {
                        strncpy(out_uid, uid_str.UTF8String, uid_cap - 1);
                        out_uid[uid_cap - 1] = '\0';
                        return 0;
                    }
                }
            }
        }

        AudioObjectID devs[128];
        UInt32 size = sizeof(devs);
        if (cspa_get_prop(kAudioObjectSystemObject, kAudioHardwarePropertyDevices,
                          kAudioObjectPropertyScopeGlobal, &size, devs) != noErr) {
            return -2;
        }
        uint32_t total = size / sizeof(AudioObjectID);
        for (uint32_t i = 0; i < total; ++i) {
            AudioObjectID dev = devs[i];
            if (cspa_count_scope_channels(dev, scope) == 0) continue;
            CFStringRef uid_ref = NULL;
            UInt32 usz = sizeof(uid_ref);
            if (cspa_get_prop(dev, kAudioDevicePropertyDeviceUID, kAudioObjectPropertyScopeGlobal, &usz, &uid_ref) != noErr || !uid_ref) {
                continue;
            }
            NSString *uid_str = (__bridge_transfer NSString *)uid_ref;
            if (cspa_is_private_or_hidden_device(dev, uid_str) || !uid_str.UTF8String) continue;
            strncpy(out_uid, uid_str.UTF8String, uid_cap - 1);
            out_uid[uid_cap - 1] = '\0';
            return 0;
        }
        return -3;
    }
}

int cspa_mac_has_public_audio_device(int is_input) {
    char uid[256] = {0};
    return (cspa_mac_copy_default_device_uid(is_input, uid, sizeof(uid)) == 0 && uid[0] != '\0') ? 1 : 0;
}

int cspa_mac_classify_device_uid(const char *device_uid,
                                 uint32_t *out_object_id,
                                 uint32_t *out_in_channels,
                                 uint32_t *out_out_channels,
                                 uint32_t *out_rate_hz,
                                 uint32_t *out_transport_type) {
    @autoreleasepool {
        if (!device_uid || device_uid[0] == '\0') return -1;
        NSString *target_uid = [NSString stringWithUTF8String:device_uid];
        if (!target_uid || target_uid.length == 0) return -1;

        AudioObjectID dev = cspa_translate_uid_to_device(target_uid);
        if (dev == 0) {
            return -1;
        }
        if (cspa_is_private_or_hidden_device(dev, target_uid)) {
            return -1;
        }
        uint32_t in_ch = cspa_count_scope_channels(dev, kAudioObjectPropertyScopeInput);
        uint32_t out_ch = cspa_count_scope_channels(dev, kAudioObjectPropertyScopeOutput);
        Float64 rate = 48000.0;
        UInt32 rsz = sizeof(rate);
        cspa_get_prop(dev, kAudioDevicePropertyNominalSampleRate, kAudioObjectPropertyScopeGlobal, &rsz, &rate);
        UInt32 transport = 0;
        UInt32 tsz = sizeof(transport);
        cspa_get_prop(dev, kAudioDevicePropertyTransportType, kAudioObjectPropertyScopeGlobal, &tsz, &transport);
        if (out_object_id) *out_object_id = (uint32_t)dev;
        if (out_in_channels) *out_in_channels = in_ch;
        if (out_out_channels) *out_out_channels = out_ch;
        if (out_rate_hz) *out_rate_hz = (uint32_t)(rate > 0.0 ? rate : 48000.0);
        if (out_transport_type) *out_transport_type = (uint32_t)transport;
        return 0;
    }
}

#define CSPA_SCK_CONTENT_CACHE_TTL_NS 250000000ULL

static pthread_mutex_t g_cspa_sck_content_cache_mu = PTHREAD_MUTEX_INITIALIZER;
static SCShareableContent *g_cspa_sck_cached_content = nil;
static uint64_t g_cspa_sck_cached_at_ns = 0ULL;
static uint64_t g_cspa_sck_fetch_count = 0ULL;

static uint64_t cspa_now_monotonic_ns(void) {
    return cspa_host_ticks_to_ns(mach_absolute_time());
}

static void cspa_invalidate_sck_shareable_cache(void) {
    pthread_mutex_lock(&g_cspa_sck_content_cache_mu);
    g_cspa_sck_cached_content = nil;
    g_cspa_sck_cached_at_ns = 0ULL;
    pthread_mutex_unlock(&g_cspa_sck_content_cache_mu);
}

static SCShareableContent *cspa_fetch_sck_shareable_content_fresh(double timeout_sec) {
    for (int attempt = 0; attempt < 2; ++attempt) {
        dispatch_semaphore_t sema = dispatch_semaphore_create(0);
        __block SCShareableContent *content = nil;
        __block NSError *err = nil;
        [SCShareableContent getShareableContentExcludingDesktopWindows:YES
                                                   onScreenWindowsOnly:NO
                                                     completionHandler:^(SCShareableContent *val, NSError *error) {
            content = val;
            err = error;
            dispatch_semaphore_signal(sema);
        }];
        bool signaled = cspa_wait_sema(sema, timeout_sec);
        if (signaled && !err && content) {
            uint64_t fetched_ns = cspa_now_monotonic_ns();
            pthread_mutex_lock(&g_cspa_sck_content_cache_mu);
            g_cspa_sck_cached_content = content;
            g_cspa_sck_cached_at_ns = fetched_ns;
            g_cspa_sck_fetch_count += 1ULL;
            pthread_mutex_unlock(&g_cspa_sck_content_cache_mu);
            return content;
        }
        if (!signaled) {
            break;
        }
        if (attempt == 0) {
            usleep(35000);
        }
    }
    return nil;
}

static SCShareableContent *cspa_lookup_cached_sck_content_for_pid(uint32_t target_pid,
                                                                  SCRunningApplication **out_app) {
    if (out_app) *out_app = nil;
    uint64_t now_ns = cspa_now_monotonic_ns();
    pthread_mutex_lock(&g_cspa_sck_content_cache_mu);
    SCShareableContent *cached = g_cspa_sck_cached_content;
    uint64_t cached_ns = g_cspa_sck_cached_at_ns;
    pthread_mutex_unlock(&g_cspa_sck_content_cache_mu);

    if (!cached || cached.displays.count == 0 || cached_ns == 0ULL || now_ns < cached_ns) {
        return nil;
    }
    if ((now_ns - cached_ns) > CSPA_SCK_CONTENT_CACHE_TTL_NS) {
        return nil;
    }
    for (SCRunningApplication *app in cached.applications) {
        if ((uint32_t)app.processID == target_pid) {
            if (out_app) *out_app = app;
            return cached;
        }
    }
    return nil;
}

uint64_t cspa_mac_test_sck_shareable_fetch_count(void) {
    pthread_mutex_lock(&g_cspa_sck_content_cache_mu);
    uint64_t count = g_cspa_sck_fetch_count;
    pthread_mutex_unlock(&g_cspa_sck_content_cache_mu);
    return count;
}

void cspa_mac_test_reset_sck_shareable_cache(void) {
    pthread_mutex_lock(&g_cspa_sck_content_cache_mu);
    g_cspa_sck_cached_content = nil;
    g_cspa_sck_cached_at_ns = 0ULL;
    g_cspa_sck_fetch_count = 0ULL;
    pthread_mutex_unlock(&g_cspa_sck_content_cache_mu);
}

int cspa_mac_list_sck_applications(CspaMacSckApp *out_buf, uint32_t max_items, uint32_t *out_count) {
    @autoreleasepool {
        if (!out_buf || !out_count || max_items == 0) return -1;
        *out_count = 0;
        if (!CGPreflightScreenCaptureAccess()) return -2;
        SCShareableContent *content = cspa_fetch_sck_shareable_content_fresh(5.0);
        if (!content) return -3;
        uint32_t written = 0;
        for (SCRunningApplication *app in content.applications) {
            if (written >= max_items) break;
            if (app.processID <= 0) continue;
            CspaMacSckApp *dst = &out_buf[written++];
            memset(dst, 0, sizeof(*dst));
            dst->pid = (uint32_t)app.processID;
            if (app.bundleIdentifier.UTF8String) {
                strncpy(dst->bundle_id, app.bundleIdentifier.UTF8String, sizeof(dst->bundle_id) - 1);
            }
            if (app.applicationName.UTF8String) {
                strncpy(dst->app_name, app.applicationName.UTF8String, sizeof(dst->app_name) - 1);
            }
        }
        *out_count = written;
        return 0;
    }
}

int cspa_mac_list_running_applications(CspaMacRunningApp *out_buf, uint32_t max_items, uint32_t *out_count) {
    @autoreleasepool {
        if (!out_buf || !out_count || max_items == 0) return -1;
        *out_count = 0;
        NSArray<NSRunningApplication *> *apps = [[NSWorkspace sharedWorkspace] runningApplications];
        if (!apps) return -2;
        uint32_t written = 0;
        for (NSRunningApplication *app in apps) {
            if (written >= max_items) break;
            pid_t pid = app.processIdentifier;
            if (pid <= 0) continue;
            CspaMacRunningApp *dst = &out_buf[written++];
            memset(dst, 0, sizeof(*dst));
            dst->pid = (uint32_t)pid;
            if (app.bundleIdentifier.UTF8String) {
                strncpy(dst->bundle_id, app.bundleIdentifier.UTF8String, sizeof(dst->bundle_id) - 1);
            }
            if (app.localizedName.UTF8String) {
                strncpy(dst->app_name, app.localizedName.UTF8String, sizeof(dst->app_name) - 1);
            }
            if (app.executableURL.path.UTF8String) {
                strncpy(dst->exe_path, app.executableURL.path.UTF8String, sizeof(dst->exe_path) - 1);
            }
        }
        *out_count = written;
        return 0;
    }
}

static bool cspa_validate_f32_lpcm_asbd(const AudioStreamBasicDescription *fmt,
                                        uint32_t *out_rate_hz,
                                        uint32_t *out_channels) {
    if (!fmt) return false;
    if (fmt->mFormatID != kAudioFormatLinearPCM) return false;
    if ((fmt->mFormatFlags & kAudioFormatFlagIsFloat) == 0) return false;
    if (fmt->mBitsPerChannel != 32) return false;
#if defined(__BIG_ENDIAN__) && __BIG_ENDIAN__
    if ((fmt->mFormatFlags & kAudioFormatFlagIsBigEndian) == 0) return false;
#else
    if ((fmt->mFormatFlags & kAudioFormatFlagIsBigEndian) != 0) return false;
#endif
    if (fmt->mChannelsPerFrame < 1 || fmt->mChannelsPerFrame > 32) return false;
    if (!(fmt->mSampleRate >= 8000.0 && fmt->mSampleRate <= 384000.0)) return false;
    uint32_t rate_hz = (uint32_t)(fmt->mSampleRate + 0.5);
    if (rate_hz < 8000 || rate_hz > 384000) return false;
    bool non_interleaved = (fmt->mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0;
    uint32_t expected_bpf = non_interleaved
        ? (uint32_t)sizeof(float)
        : (uint32_t)(sizeof(float) * fmt->mChannelsPerFrame);
    if (fmt->mBytesPerFrame != 0 && fmt->mBytesPerFrame != expected_bpf) return false;
    if (out_rate_hz) *out_rate_hz = rate_hz;
    if (out_channels) *out_channels = (uint32_t)fmt->mChannelsPerFrame;
    return true;
}

int cspa_mac_validate_asbd_fields(uint32_t format_id,
                                  uint32_t format_flags,
                                  uint32_t bits_per_channel,
                                  double sample_rate,
                                  uint32_t channels_per_frame,
                                  uint32_t bytes_per_frame,
                                  uint32_t *out_rate_hz,
                                  uint32_t *out_channels) {
    AudioStreamBasicDescription fmt;
    memset(&fmt, 0, sizeof(fmt));
    fmt.mFormatID = format_id;
    fmt.mFormatFlags = format_flags;
    fmt.mBitsPerChannel = bits_per_channel;
    fmt.mSampleRate = sample_rate;
    fmt.mChannelsPerFrame = channels_per_frame;
    fmt.mBytesPerFrame = bytes_per_frame;
    return cspa_validate_f32_lpcm_asbd(&fmt, out_rate_hz, out_channels) ? 0 : -14;
}

static uint32_t cspa_configure_private_aggregate_buffer_frames(AudioObjectID aggregate, uint32_t rate_hz) {
    uint32_t desired = (rate_hz + 99u) / 100u;
    if (desired < 1u) desired = 1u;
    if (desired > 4096u) desired = 4096u;

    AudioValueRange range = {0.0, 0.0};
    UInt32 rsz = sizeof(range);
    OSStatus rst = cspa_get_prop(aggregate, kAudioDevicePropertyBufferFrameSizeRange,
                                 kAudioObjectPropertyScopeGlobal, &rsz, &range);
    if (rst != noErr || range.mMaximum < 1.0) {
        rsz = sizeof(range);
        rst = cspa_get_prop(aggregate, kAudioDevicePropertyBufferFrameSizeRange,
                            kAudioObjectPropertyScopeInput, &rsz, &range);
    }
    uint32_t target = desired;
    if (rst == noErr && range.mMaximum >= 1.0) {
        uint32_t min_f = (range.mMinimum >= 1.0) ? (uint32_t)(range.mMinimum + 0.5) : 1u;
        uint32_t max_f = (uint32_t)(range.mMaximum + 0.5);
        if (max_f < min_f) max_f = min_f;
        if (target < min_f) target = min_f;
        if (target > max_f) target = max_f;
    }

    UInt32 set_frames = (UInt32)target;
    AudioObjectPropertyAddress addr = {
        kAudioDevicePropertyBufferFrameSize,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectSetPropertyData(aggregate, &addr, 0, NULL, sizeof(set_frames), &set_frames) != noErr) {
        addr.mScope = kAudioObjectPropertyScopeInput;
        (void)AudioObjectSetPropertyData(aggregate, &addr, 0, NULL, sizeof(set_frames), &set_frames);
    }

    UInt32 actual = 0;
    UInt32 asz = sizeof(actual);
    if (cspa_get_prop(aggregate, kAudioDevicePropertyBufferFrameSize,
                      kAudioObjectPropertyScopeGlobal, &asz, &actual) != noErr || actual == 0) {
        asz = sizeof(actual);
        (void)cspa_get_prop(aggregate, kAudioDevicePropertyBufferFrameSize,
                            kAudioObjectPropertyScopeInput, &asz, &actual);
    }
    return actual > 0 ? (uint32_t)actual : target;
}

typedef struct {
    AudioObjectID tap;
    AudioObjectID aggregate;
    AudioDeviceIOProcID io_proc;
    bool started;
    bool is_process_tap;
    uint32_t active_process_count;
    uint32_t buffer_frames;
    CspaAudioPacketCallback callback;
    void *user_data;
} CspaCoreAudioTapSession;

static OSStatus cspa_tap_io_proc(AudioObjectID device,
                                 const AudioTimeStamp *now,
                                 const AudioBufferList *input,
                                 const AudioTimeStamp *input_time,
                                 AudioBufferList *output,
                                 const AudioTimeStamp *output_time,
                                 void *client_data) {
    (void)device; (void)now; (void)output_time;
    if (output) {
        for (UInt32 i = 0; i < output->mNumberBuffers; ++i) {
            if (output->mBuffers[i].mData && output->mBuffers[i].mDataByteSize > 0) {
                memset(output->mBuffers[i].mData, 0, output->mBuffers[i].mDataByteSize);
            }
        }
    }
    CspaCoreAudioTapSession *sess = (CspaCoreAudioTapSession *)client_data;
    if (!sess || !sess->callback || !input || input->mNumberBuffers == 0) return noErr;
    if (sess->is_process_tap && __atomic_load_n(&sess->active_process_count, __ATOMIC_SEQ_CST) == 0) {
        return noErr;
    }

    uint32_t num_bufs = input->mNumberBuffers;
    if (num_bufs > 32) return noErr;
    const float *ptrs[32] = {0};
    uint32_t chans[32] = {0};
    uint32_t frames = 0;
    for (uint32_t i = 0; i < num_bufs; ++i) {
        const AudioBuffer *b = &input->mBuffers[i];
        if (!b->mData || b->mNumberChannels == 0 || b->mDataByteSize == 0) return noErr;
        uint32_t f = b->mDataByteSize / (sizeof(float) * b->mNumberChannels);
        if (i == 0) frames = f;
        else if (f != frames) return noErr;
        ptrs[i] = (const float *)b->mData;
        chans[i] = b->mNumberChannels;
    }
    if (frames == 0) return noErr;

    uint32_t ts_valid = (input_time && (input_time->mFlags & kAudioTimeStampHostTimeValid)) ? 1u : 0u;
    uint64_t ts_ns = ts_valid ? cspa_host_ticks_to_ns(input_time->mHostTime) : 0ULL;
    sess->callback(sess->user_data, num_bufs, ptrs, chans, frames, ts_ns, ts_valid);
    return noErr;
}

int cspa_mac_prepare_coreaudio_tap(const uint32_t *process_objects,
                                   uint32_t process_count,
                                   int is_process_tap,
                                   const char *device_uid,
                                   int mute_tap,
                                   CspaAudioPacketCallback callback,
                                   void *user_data,
                                   uint32_t *out_rate_hz,
                                   uint32_t *out_channels,
                                   uint32_t *out_buffer_frames,
                                   void **out_handle) {
    @autoreleasepool {
        if (!callback || !out_handle) return -1;
        *out_handle = NULL;
        if (out_buffer_frames) *out_buffer_frames = 0;
        if (cspa_mac_bundle_missing_usage_description("NSAudioCaptureUsageDescription")) {
            return -13;
        }
        if (@available(macOS 14.2, *)) {
            NSMutableArray<NSNumber *> *proc_array = [NSMutableArray arrayWithCapacity:process_count];
            for (uint32_t i = 0; i < process_count; ++i) {
                [proc_array addObject:@(process_objects[i])];
            }

            CATapDescription *desc = nil;
            NSString *resolved_uid = nil;
#if defined(CSPA_NATIVE_TESTS)
            bool force_mono_mixdown = (device_uid && strcmp(device_uid, "__cspa_test_mono_mixdown__") == 0);
#else
            bool force_mono_mixdown = false;
#endif
            if (!force_mono_mixdown && device_uid && device_uid[0] != '\0') {
                if (is_process_tap == 0 && process_count == 0) {
                    uint32_t obj_id = 0, in_ch = 0, out_ch = 0, rate_hz = 0, transport = 0;
                    if (cspa_mac_classify_device_uid(device_uid, &obj_id, &in_ch, &out_ch, &rate_hz, &transport) != 0) {
                        return -11;
                    }
                    if (out_ch == 0 && in_ch > 0) {
                        return -10;
                    }
                }
                resolved_uid = [NSString stringWithUTF8String:device_uid];
            } else {
                AudioObjectID def_dev = 0;
                UInt32 def_size = sizeof(def_dev);
                if (cspa_get_prop(kAudioObjectSystemObject, kAudioHardwarePropertyDefaultOutputDevice,
                                  kAudioObjectPropertyScopeGlobal, &def_size, &def_dev) == noErr && def_dev != 0) {
                    CFStringRef uid_ref = NULL;
                    UInt32 uid_size = sizeof(uid_ref);
                    if (cspa_get_prop(def_dev, kAudioDevicePropertyDeviceUID,
                                      kAudioObjectPropertyScopeGlobal, &uid_size, &uid_ref) == noErr && uid_ref) {
                        resolved_uid = (__bridge_transfer NSString *)uid_ref;
                    }
                }
            }
            if (force_mono_mixdown) {
                desc = [[CATapDescription alloc] initMonoMixdownOfProcesses:proc_array];
                if (desc) desc.exclusive = NO;
            } else if (is_process_tap != 0 || process_count > 0) {
                if (resolved_uid && resolved_uid.length > 0) {
                    desc = [[CATapDescription alloc] initWithProcesses:proc_array andDeviceUID:resolved_uid withStream:0];
                } else {
                    desc = [[CATapDescription alloc] initStereoMixdownOfProcesses:proc_array];
                }
                if (desc) desc.exclusive = NO;
            } else {
                if (resolved_uid && resolved_uid.length > 0) {
                    desc = [[CATapDescription alloc] initExcludingProcesses:@[] andDeviceUID:resolved_uid withStream:0];
                } else {
                    desc = [[CATapDescription alloc] initStereoGlobalTapButExcludeProcesses:@[]];
                }
            }
            if (!desc) return -2;
            desc.name = @"CSPA CoreAudio Tap";
            desc.privateTap = YES;
            desc.muteBehavior = mute_tap ? CATapMuted : CATapUnmuted;

            AudioObjectID tap = 0;
            OSStatus st = AudioHardwareCreateProcessTap(desc, &tap);
            if (cspa_is_tcc_denied_osstatus(st)) return -13;
            if (st != noErr || tap == 0) return -3;

            AudioStreamBasicDescription tap_fmt = {0};
            UInt32 fmt_size = sizeof(tap_fmt);
            if (cspa_get_prop(tap, kAudioTapPropertyFormat, kAudioObjectPropertyScopeGlobal, &fmt_size, &tap_fmt) != noErr) {
                AudioHardwareDestroyProcessTap(tap);
                return -4;
            }
            uint32_t valid_rate_hz = 0;
            uint32_t valid_channels = 0;
            if (!cspa_validate_f32_lpcm_asbd(&tap_fmt, &valid_rate_hz, &valid_channels)) {
                AudioHardwareDestroyProcessTap(tap);
                return -14;
            }
            if (out_rate_hz) *out_rate_hz = valid_rate_hz;
            if (out_channels) *out_channels = valid_channels;

            NSString *agg_uid = [NSString stringWithFormat:@"cspa-private-agg-%@", [[NSUUID UUID] UUIDString]];
            NSDictionary *agg_props = @{
                @kAudioAggregateDeviceNameKey: @"CSPA Private Aggregate",
                @kAudioAggregateDeviceUIDKey: agg_uid,
                @kAudioAggregateDeviceIsPrivateKey: @YES,
                @kAudioAggregateDeviceTapAutoStartKey: @YES,
                @kAudioAggregateDeviceTapListKey: @[@{
                    @kAudioSubTapUIDKey: [desc.UUID UUIDString],
                    @kAudioSubTapDriftCompensationKey: @NO
                }]
            };
            AudioObjectID aggregate = 0;
            st = AudioHardwareCreateAggregateDevice((__bridge CFDictionaryRef)agg_props, &aggregate);
            if (st != noErr || aggregate == 0) {
                AudioHardwareDestroyProcessTap(tap);
                return -5;
            }

            uint32_t applied_buf_frames = cspa_configure_private_aggregate_buffer_frames(aggregate, valid_rate_hz);
            if (out_buffer_frames) *out_buffer_frames = applied_buf_frames;

            CspaCoreAudioTapSession *sess = (CspaCoreAudioTapSession *)calloc(1, sizeof(CspaCoreAudioTapSession));
            sess->tap = tap;
            sess->aggregate = aggregate;
            sess->is_process_tap = (is_process_tap != 0 || process_count > 0);
            sess->active_process_count = process_count;
            sess->buffer_frames = applied_buf_frames;
            sess->callback = callback;
            sess->user_data = user_data;
            sess->io_proc = NULL;
            sess->started = false;
            *out_handle = sess;
            return 0;
        }
        return -12;
    }
}

int cspa_mac_start_coreaudio_tap(void *handle) {
    @autoreleasepool {
        if (!handle) return -1;
        CspaCoreAudioTapSession *sess = (CspaCoreAudioTapSession *)handle;
        if (sess->started) return 0;
        OSStatus st = AudioDeviceCreateIOProcID(sess->aggregate, cspa_tap_io_proc, sess, &sess->io_proc);
        if (st != noErr || !sess->io_proc) {
            sess->io_proc = NULL;
            return -6;
        }
        st = AudioDeviceStart(sess->aggregate, sess->io_proc);
        if (st != noErr) {
            AudioDeviceDestroyIOProcID(sess->aggregate, sess->io_proc);
            sess->io_proc = NULL;
            return -7;
        }
        sess->started = true;
        return 0;
    }
}

int cspa_mac_update_coreaudio_tap_processes(void *handle, const uint32_t *process_objects, uint32_t process_count) {
    @autoreleasepool {
        if (!handle) return -1;
        if (@available(macOS 14.2, *)) {
            CspaCoreAudioTapSession *sess = (CspaCoreAudioTapSession *)handle;
            sess->is_process_tap = true;
            __atomic_store_n(&sess->active_process_count, process_count, __ATOMIC_SEQ_CST);
            if (process_count == 0) {
                return 0;
            }
            CATapDescription *desc = nil;
            UInt32 size = sizeof(desc);
            OSStatus st = cspa_get_prop(sess->tap, kAudioTapPropertyDescription, kAudioObjectPropertyScopeGlobal, &size, &desc);
            if (st != noErr || !desc) return -2;

            NSMutableArray<NSNumber *> *proc_array = [NSMutableArray arrayWithCapacity:process_count];
            for (uint32_t i = 0; i < process_count; ++i) {
                [proc_array addObject:@(process_objects[i])];
            }
            desc.exclusive = NO;
            desc.processes = proc_array;
            AudioObjectPropertyAddress addr = {
                kAudioTapPropertyDescription,
                kAudioObjectPropertyScopeGlobal,
                kAudioObjectPropertyElementMain
            };
            st = AudioObjectSetPropertyData(sess->tap, &addr, 0, NULL, sizeof(desc), &desc);
            if (cspa_is_tcc_denied_osstatus(st)) return -13;
            return st == noErr ? 0 : -3;
        }
        return -12;
    }
}

int cspa_mac_close_coreaudio_tap(void *handle) {
    @autoreleasepool {
        if (!handle) return 0;
        CspaCoreAudioTapSession *sess = (CspaCoreAudioTapSession *)handle;
        int rc = 0;
        if (sess->started && sess->aggregate && sess->io_proc) {
            if (AudioDeviceStop(sess->aggregate, sess->io_proc) != noErr) rc = -1;
            sess->started = false;
        }
        if (sess->aggregate && sess->io_proc) {
            if (AudioDeviceDestroyIOProcID(sess->aggregate, sess->io_proc) != noErr) rc = -2;
            sess->io_proc = NULL;
        }
        if (sess->aggregate) {
            if (AudioHardwareDestroyAggregateDevice(sess->aggregate) != noErr) rc = -3;
            sess->aggregate = 0;
        }
        if (sess->tap) {
            if (@available(macOS 14.2, *)) {
                if (AudioHardwareDestroyProcessTap(sess->tap) != noErr) rc = -4;
            }
            sess->tap = 0;
        }
        free(sess);
        return rc;
    }
}

typedef void (*CspaReleaseUserDataFn)(void *user_data);

static uint64_t cspa_cmtime_to_ns(CMTime pts) {
    if (!CMTIME_IS_NUMERIC(pts) || pts.value <= 0 || pts.timescale <= 0) {
        return 0ULL;
    }
    __uint128_t num = (__uint128_t)(uint64_t)pts.value * (__uint128_t)1000000000ULL;
    __uint128_t ns = num / (__uint128_t)(uint32_t)pts.timescale;
    if (ns > (__uint128_t)UINT64_MAX) {
        return UINT64_MAX;
    }
    return (uint64_t)ns;
}

uint64_t cspa_mac_cmtime_value_timescale_to_ns(int64_t value, int32_t timescale, uint32_t flags) {
    CMTime pts;
    memset(&pts, 0, sizeof(pts));
    pts.value = value;
    pts.timescale = timescale;
    pts.flags = (CMTimeFlags)flags;
    return cspa_cmtime_to_ns(pts);
}

@interface CspaSckOutputDelegate : NSObject <SCStreamOutput, SCStreamDelegate> {
@public
    CspaAudioPacketCallback callback;
    void *user_data;
    CspaReleaseUserDataFn release_user_data;
    uint32_t disarmed;
}
- (void)disarmAndReleaseContext;
@end

@implementation CspaSckOutputDelegate
- (void)disarmAndReleaseContext {
    __atomic_store_n(&self->disarmed, 1u, __ATOMIC_SEQ_CST);
    void *ud = __atomic_exchange_n(&self->user_data, NULL, __ATOMIC_SEQ_CST);
    CspaReleaseUserDataFn rel = self->release_user_data;
    self->release_user_data = NULL;
    self->callback = NULL;
    if (ud && rel) {
        rel(ud);
    }
}
- (void)dealloc {
    [self disarmAndReleaseContext];
}
- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    (void)stream; (void)error;
}
- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sample ofType:(SCStreamOutputType)type {
    (void)stream;
    if (__atomic_load_n(&self->disarmed, __ATOMIC_SEQ_CST) != 0) return;
    CspaAudioPacketCallback cb = self->callback;
    void *ud = __atomic_load_n(&self->user_data, __ATOMIC_SEQ_CST);
    if (type != SCStreamOutputTypeAudio || !CMSampleBufferDataIsReady(sample) || !cb || !ud) return;
    CMItemCount frames = CMSampleBufferGetNumSamples(sample);
    if (frames <= 0) return;

    struct { AudioBufferList list; AudioBuffer extra; } storage;
    memset(&storage, 0, sizeof(storage));
    CMBlockBufferRef retained = NULL;
    OSStatus st = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sample, NULL, &storage.list, sizeof(storage),
        kCFAllocatorDefault, kCFAllocatorDefault, 0, &retained);
    if (st != noErr) {
        return;
    }

    uint32_t num_bufs = storage.list.mNumberBuffers;
    if (num_bufs == 0 || num_bufs > 2) {
        if (retained) CFRelease(retained);
        return;
    }
    const float *ptrs[8] = {0};
    uint32_t chans[8] = {0};
    bool valid = true;
    for (uint32_t i = 0; i < num_bufs; ++i) {
        AudioBuffer b = storage.list.mBuffers[i];
        if (!b.mData || b.mNumberChannels == 0 ||
            b.mDataByteSize != (uint32_t)frames * sizeof(float) * b.mNumberChannels) {
            valid = false;
            break;
        }
        ptrs[i] = (const float *)b.mData;
        chans[i] = b.mNumberChannels;
    }
    if (valid && __atomic_load_n(&self->disarmed, __ATOMIC_SEQ_CST) == 0) {
        CMTime pts = CMSampleBufferGetPresentationTimeStamp(sample);
        uint32_t ts_valid = (CMTIME_IS_NUMERIC(pts) && pts.value > 0 && pts.timescale > 0) ? 1u : 0u;
        uint64_t ts_ns = ts_valid ? cspa_cmtime_to_ns(pts) : 0ULL;
        cb(ud, num_bufs, ptrs, chans, (uint32_t)frames, ts_ns, ts_valid);
    }
    if (retained) CFRelease(retained);
}
@end

typedef struct {
    void *stream_ref;
    void *delegate_ref;
    dispatch_queue_t queue;
} CspaSckStreamSession;

static int cspa_teardown_sck_components(SCStream *stream,
                                        CspaSckOutputDelegate *delegate,
                                        dispatch_queue_t queue,
                                        double stop_timeout_sec) {
    int rc = 0;
    if (delegate) {
        __atomic_store_n(&delegate->disarmed, 1u, __ATOMIC_SEQ_CST);
    }
    if (stream) {
        dispatch_semaphore_t stop_sema = dispatch_semaphore_create(0);
        __block NSError *stop_err = nil;
        [stream stopCaptureWithCompletionHandler:^(NSError *value) {
            stop_err = value;
            dispatch_semaphore_signal(stop_sema);
        }];
        if (!cspa_wait_sema(stop_sema, stop_timeout_sec) || stop_err) {
            rc = -5;
        }
    }
    if (queue) {
        dispatch_sync(queue, ^{});
    }
    if (delegate) {
        [delegate disarmAndReleaseContext];
    }
    return rc;
}

int cspa_mac_open_sck_app_stream(uint32_t target_pid,
                                 int exclude_current_process,
                                 CspaAudioPacketCallback callback,
                                 void *user_data,
                                 CspaReleaseUserDataFn release_user_data,
                                 uint32_t *out_rate_hz,
                                 uint32_t *out_channels,
                                 void **out_handle) {
    @autoreleasepool {
        if (!callback || !out_handle) {
            if (user_data && release_user_data) release_user_data(user_data);
            return -1;
        }
        *out_handle = NULL;
        if (!CGPreflightScreenCaptureAccess()) {
            if (user_data && release_user_data) release_user_data(user_data);
            return -1;
        }

        SCRunningApplication *selected = nil;
        bool used_cached_content = false;
        SCShareableContent *content = cspa_lookup_cached_sck_content_for_pid(target_pid, &selected);
        if (content && selected) {
            used_cached_content = true;
        } else {
            content = cspa_fetch_sck_shareable_content_fresh(5.0);
            if (!content || content.displays.count == 0) {
                if (user_data && release_user_data) release_user_data(user_data);
                return -2;
            }
            for (SCRunningApplication *app in content.applications) {
                if ((uint32_t)app.processID == target_pid) {
                    selected = app;
                    break;
                }
            }
            if (!selected) {
                if (user_data && release_user_data) release_user_data(user_data);
                return -6;
            }
        }

        SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:content.displays[0]
                                                     includingApplications:@[selected]
                                                          exceptingWindows:@[]];
        SCStreamConfiguration *cfg = [[SCStreamConfiguration alloc] init];
        cfg.capturesAudio = YES;
        cfg.excludesCurrentProcessAudio = exclude_current_process ? YES : NO;
        cfg.sampleRate = 48000;
        cfg.channelCount = 2;
        cfg.width = 2;
        cfg.height = 2;
        cfg.minimumFrameInterval = CMTimeMake(1, 1);

        for (int attempt = 0; attempt < 2; ++attempt) {
            CspaSckOutputDelegate *delegate = [[CspaSckOutputDelegate alloc] init];
            delegate->callback = callback;
            delegate->user_data = user_data;
            delegate->release_user_data = release_user_data;
            delegate->disarmed = 0u;
            dispatch_queue_t queue = dispatch_queue_create("cspa.macos.sck.audio", DISPATCH_QUEUE_SERIAL);
            SCStream *stream = [[SCStream alloc] initWithFilter:filter configuration:cfg delegate:delegate];
            NSError *add_err = nil;
            if (![stream addStreamOutput:delegate type:SCStreamOutputTypeAudio sampleHandlerQueue:queue error:&add_err]) {
                [delegate disarmAndReleaseContext];
                return -3;
            }
            dispatch_semaphore_t sema = dispatch_semaphore_create(0);
            __block NSError *start_err = nil;
            [stream startCaptureWithCompletionHandler:^(NSError *value) {
                start_err = value;
                dispatch_semaphore_signal(sema);
            }];
            bool signaled = cspa_wait_sema(sema, 6.0);
            if (signaled && !start_err) {
                if (out_rate_hz) *out_rate_hz = 48000;
                if (out_channels) *out_channels = 2;

                CspaSckStreamSession *sess = (CspaSckStreamSession *)calloc(1, sizeof(CspaSckStreamSession));
                sess->stream_ref = (__bridge_retained void *)stream;
                sess->delegate_ref = (__bridge_retained void *)delegate;
                sess->queue = queue;
                *out_handle = sess;
                return 0;
            }
            if (signaled && attempt == 0) {
                __atomic_store_n(&delegate->disarmed, 1u, __ATOMIC_SEQ_CST);
                __atomic_store_n(&delegate->user_data, NULL, __ATOMIC_SEQ_CST);
                delegate->release_user_data = NULL;
                delegate->callback = NULL;
                (void)cspa_teardown_sck_components(stream, delegate, queue, 2.0);
                if (used_cached_content) {
                    cspa_invalidate_sck_shareable_cache();
                    used_cached_content = false;
                    content = cspa_fetch_sck_shareable_content_fresh(5.0);
                    selected = nil;
                    if (content && content.displays.count > 0) {
                        for (SCRunningApplication *app in content.applications) {
                            if ((uint32_t)app.processID == target_pid) {
                                selected = app;
                                break;
                            }
                        }
                    }
                    if (!content || content.displays.count == 0 || !selected) {
                        if (user_data && release_user_data) release_user_data(user_data);
                        return !content || content.displays.count == 0 ? -2 : -6;
                    }
                    filter = [[SCContentFilter alloc] initWithDisplay:content.displays[0]
                                                includingApplications:@[selected]
                                                     exceptingWindows:@[]];
                }
                usleep(50000);
                continue;
            }
            (void)cspa_teardown_sck_components(stream, delegate, queue, 2.0);
            return -4;
        }
        if (user_data && release_user_data) release_user_data(user_data);
        return -4;
    }
}

int cspa_mac_close_sck_app_stream(void *handle) {
    @autoreleasepool {
        if (!handle) return 0;
        CspaSckStreamSession *sess = (CspaSckStreamSession *)handle;
        SCStream *stream = (__bridge_transfer SCStream *)sess->stream_ref;
        CspaSckOutputDelegate *delegate = (__bridge_transfer CspaSckOutputDelegate *)sess->delegate_ref;
        dispatch_queue_t queue = sess->queue;
        sess->stream_ref = NULL;
        sess->delegate_ref = NULL;
        sess->queue = nil;
        int rc = cspa_teardown_sck_components(stream, delegate, queue, 5.0);
        free(sess);
        return rc;
    }
}

typedef struct {
    AudioObjectID device;
    AudioDeviceIOProcID io_proc;
    bool started;
    CspaAudioPacketCallback callback;
    void *user_data;
} CspaCoreAudioInputSession;

static OSStatus cspa_input_io_proc(AudioObjectID device,
                                   const AudioTimeStamp *now,
                                   const AudioBufferList *input,
                                   const AudioTimeStamp *input_time,
                                   AudioBufferList *output,
                                   const AudioTimeStamp *output_time,
                                   void *client_data) {
    (void)device; (void)now; (void)output; (void)output_time;
    CspaCoreAudioInputSession *sess = (CspaCoreAudioInputSession *)client_data;
    if (!sess || !sess->callback || !input || input->mNumberBuffers == 0) return noErr;

    uint32_t num_bufs = input->mNumberBuffers;
    if (num_bufs > 32) return noErr;
    const float *ptrs[32] = {0};
    uint32_t chans[32] = {0};
    uint32_t frames = 0;
    for (uint32_t i = 0; i < num_bufs; ++i) {
        const AudioBuffer *b = &input->mBuffers[i];
        if (!b->mData || b->mNumberChannels == 0 || b->mDataByteSize == 0) return noErr;
        uint32_t f = b->mDataByteSize / (sizeof(float) * b->mNumberChannels);
        if (i == 0) frames = f;
        else if (f != frames) return noErr;
        ptrs[i] = (const float *)b->mData;
        chans[i] = b->mNumberChannels;
    }
    if (frames == 0) return noErr;

    uint32_t ts_valid = (input_time && (input_time->mFlags & kAudioTimeStampHostTimeValid)) ? 1u : 0u;
    uint64_t ts_ns = ts_valid ? cspa_host_ticks_to_ns(input_time->mHostTime) : 0ULL;
    sess->callback(sess->user_data, num_bufs, ptrs, chans, frames, ts_ns, ts_valid);
    return noErr;
}

int cspa_mac_open_coreaudio_input(const char *device_uid,
                                  int auth_override,
                                  int allow_prompt,
                                  CspaAudioPacketCallback callback,
                                  void *user_data,
                                  uint32_t *out_rate_hz,
                                  uint32_t *out_channels,
                                  char *out_resolved_uid,
                                  uint32_t resolved_uid_cap,
                                  void **out_handle) {
    @autoreleasepool {
        if (!callback || !out_handle) return -1;
        *out_handle = NULL;
        if (auth_override < 0 && cspa_mac_bundle_missing_usage_description("NSMicrophoneUsageDescription")) {
            return -12;
        }

        AudioObjectID dev = 0;
        uint32_t in_ch = 0, out_ch = 0, rate_hz = 48000, transport = 0;
        NSString *resolved_uid_str = nil;

        if (device_uid && device_uid[0] != '\0') {
            uint32_t obj_id = 0;
            if (cspa_mac_classify_device_uid(device_uid, &obj_id, &in_ch, &out_ch, &rate_hz, &transport) != 0 || obj_id == 0) {
                return -11;
            }
            if (in_ch == 0) {
                return out_ch > 0 ? -10 : -11;
            }
            dev = (AudioObjectID)obj_id;
            resolved_uid_str = [NSString stringWithUTF8String:device_uid];
        } else {
            UInt32 dsz = sizeof(dev);
            if (cspa_get_prop(kAudioObjectSystemObject, kAudioHardwarePropertyDefaultInputDevice,
                              kAudioObjectPropertyScopeGlobal, &dsz, &dev) != noErr || dev == 0) {
                return -11;
            }
            in_ch = cspa_count_scope_channels(dev, kAudioObjectPropertyScopeInput);
            if (in_ch == 0) {
                return -11;
            }
            CFStringRef uid_ref = NULL;
            UInt32 usz = sizeof(uid_ref);
            if (cspa_get_prop(dev, kAudioDevicePropertyDeviceUID, kAudioObjectPropertyScopeGlobal, &usz, &uid_ref) == noErr && uid_ref) {
                resolved_uid_str = (__bridge_transfer NSString *)uid_ref;
            }
            UInt32 tsz = sizeof(transport);
            cspa_get_prop(dev, kAudioDevicePropertyTransportType, kAudioObjectPropertyScopeGlobal, &tsz, &transport);
        }

        bool is_virtual = (transport == kAudioDeviceTransportTypeVirtual ||
                           transport == kAudioDeviceTransportTypeAggregate);
        int auth = (auth_override >= 0) ? auth_override : cspa_mac_microphone_auth_status();
        if (auth == 1 || auth == 2) {
            return -12;
        }
        if (auth == 0 && !is_virtual) {
            if (allow_prompt == 0 || auth_override >= 0) {
                return -12;
            }
            int req_auth = cspa_mac_request_microphone_access(10.0);
            if (req_auth != 3) {
                return (req_auth == 0) ? -13 : -12;
            }
        }

        AudioStreamBasicDescription in_fmt = {0};
        UInt32 fsz = sizeof(in_fmt);
        if (cspa_get_prop(dev, kAudioDevicePropertyStreamFormat, kAudioObjectPropertyScopeInput, &fsz, &in_fmt) != noErr) {
            return -2;
        }
        uint32_t valid_rate_hz = 0;
        uint32_t valid_channels = 0;
        if (!cspa_validate_f32_lpcm_asbd(&in_fmt, &valid_rate_hz, &valid_channels)) {
            return -14;
        }

        if (out_rate_hz) *out_rate_hz = valid_rate_hz;
        if (out_channels) *out_channels = valid_channels;
        if (out_resolved_uid && resolved_uid_cap > 0) {
            memset(out_resolved_uid, 0, resolved_uid_cap);
            if (resolved_uid_str && resolved_uid_str.UTF8String) {
                strncpy(out_resolved_uid, resolved_uid_str.UTF8String, resolved_uid_cap - 1);
            }
        }

        CspaCoreAudioInputSession *sess =
            (CspaCoreAudioInputSession *)calloc(1, sizeof(CspaCoreAudioInputSession));
        if (!sess) return -4;
        sess->device = dev;
        sess->callback = callback;
        sess->user_data = user_data;

        OSStatus st = AudioDeviceCreateIOProcID(dev, cspa_input_io_proc, sess, &sess->io_proc);
        if (st != noErr || !sess->io_proc) {
            free(sess);
            return -5;
        }
        st = AudioDeviceStart(dev, sess->io_proc);
        if (st != noErr) {
            AudioDeviceDestroyIOProcID(dev, sess->io_proc);
            free(sess);
            return -6;
        }
        sess->started = true;
        *out_handle = sess;
        return 0;
    }
}

int cspa_mac_close_coreaudio_input(void *handle) {
    @autoreleasepool {
        if (!handle) return 0;
        CspaCoreAudioInputSession *sess = (CspaCoreAudioInputSession *)handle;
        int rc = 0;
        if (sess->started && sess->device && sess->io_proc) {
            if (AudioDeviceStop(sess->device, sess->io_proc) != noErr) rc = -1;
            sess->started = false;
        }
        if (sess->device && sess->io_proc) {
            if (AudioDeviceDestroyIOProcID(sess->device, sess->io_proc) != noErr) rc = -2;
            sess->io_proc = NULL;
        }
        free(sess);
        return rc;
    }
}

#if defined(CSPA_NATIVE_TESTS)
int cspa_mac_test_sck_delegate_uaf_race(CspaAudioPacketCallback callback,
                                        void *user_data,
                                        CspaReleaseUserDataFn release_user_data,
                                        uint32_t late_delay_ms) {
    @autoreleasepool {
        if (!callback || !user_data || !release_user_data) return -1;
        CspaSckOutputDelegate *delegate = [[CspaSckOutputDelegate alloc] init];
        delegate->callback = callback;
        delegate->user_data = user_data;
        delegate->release_user_data = release_user_data;
        delegate->disarmed = 0u;
        dispatch_queue_t queue = dispatch_queue_create("cspa.macos.sck.test.uaf", DISPATCH_QUEUE_SERIAL);

        // Schedule a simulated in-flight + late audio callback on the serial SCK queue.
        dispatch_async(queue, ^{
            float samples[96] = {0.25f};
            const float *ptrs[1] = {samples};
            uint32_t chans[1] = {2};
            if (__atomic_load_n(&delegate->disarmed, __ATOMIC_SEQ_CST) == 0) {
                void *ud = __atomic_load_n(&delegate->user_data, __ATOMIC_SEQ_CST);
                CspaAudioPacketCallback cb = delegate->callback;
                if (cb && ud) {
                    cb(ud, 1, ptrs, chans, 48, 1000000ULL, 1u);
                }
            }
        });
        dispatch_after(
            dispatch_time(DISPATCH_TIME_NOW, (int64_t)late_delay_ms * 1000000LL),
            queue,
            ^{
                float samples[96] = {0.5f};
                const float *ptrs[1] = {samples};
                uint32_t chans[1] = {2};
                if (__atomic_load_n(&delegate->disarmed, __ATOMIC_SEQ_CST) == 0) {
                    void *ud = __atomic_load_n(&delegate->user_data, __ATOMIC_SEQ_CST);
                    CspaAudioPacketCallback cb = delegate->callback;
                    if (cb && ud) {
                        cb(ud, 1, ptrs, chans, 48, 2000000ULL, 1u);
                    }
                }
            });

        // Immediately execute the exact timeout/close teardown sequence while `delegate`
        // is still retained by the delayed block (`SCStream` late-completion equivalent).
        (void)cspa_teardown_sck_components(nil, delegate, queue, 0.5);
        usleep((late_delay_ms + 10u) * 1000u);
        dispatch_sync(queue, ^{});
        return 0;
    }
}

int cspa_mac_query_device_buffer_frame_size(const char *device_uid,
                                            uint32_t *out_frames,
                                            uint32_t *out_min_frames,
                                            uint32_t *out_max_frames) {
    @autoreleasepool {
        if (!device_uid || device_uid[0] == '\0' || !out_frames) return -1;
        NSString *uid_str = [NSString stringWithUTF8String:device_uid];
        AudioObjectID dev = cspa_translate_uid_to_device(uid_str);
        if (dev == 0) return -2;
        UInt32 cur = 0;
        UInt32 csz = sizeof(cur);
        if (cspa_get_prop(dev, kAudioDevicePropertyBufferFrameSize,
                          kAudioObjectPropertyScopeGlobal, &csz, &cur) != noErr || cur == 0) {
            csz = sizeof(cur);
            if (cspa_get_prop(dev, kAudioDevicePropertyBufferFrameSize,
                              kAudioObjectPropertyScopeOutput, &csz, &cur) != noErr) {
                return -3;
            }
        }
        *out_frames = (uint32_t)cur;
        AudioValueRange range = {0.0, 0.0};
        UInt32 rsz = sizeof(range);
        if (cspa_get_prop(dev, kAudioDevicePropertyBufferFrameSizeRange,
                          kAudioObjectPropertyScopeGlobal, &rsz, &range) == noErr && range.mMaximum >= 1.0) {
            if (out_min_frames) *out_min_frames = (uint32_t)(range.mMinimum + 0.5);
            if (out_max_frames) *out_max_frames = (uint32_t)(range.mMaximum + 0.5);
        } else {
            if (out_min_frames) *out_min_frames = 0;
            if (out_max_frames) *out_max_frames = 0;
        }
        return 0;
    }
}

typedef struct {
    AudioObjectID tap;
    AudioObjectID aggregate;
} CspaTestVirtualMic;

int cspa_mac_create_test_virtual_mic(uint32_t target_pid,
                                     int mono,
                                     const char *uid_cstr,
                                     void **out_handle) {
    @autoreleasepool {
        if (!uid_cstr || uid_cstr[0] == '\0' || !out_handle || target_pid == 0) return -1;
        *out_handle = NULL;
        if (@available(macOS 14.2, *)) {
            uint32_t proc_obj = 0;
            if (cspa_mac_translate_pid_to_process_object(target_pid, &proc_obj) != 0 || proc_obj == 0) {
                return -2;
            }

            AudioObjectID def_out = 0;
            UInt32 dsz = sizeof(def_out);
            NSString *out_uid = nil;
            if (cspa_get_prop(kAudioObjectSystemObject, kAudioHardwarePropertyDefaultOutputDevice,
                              kAudioObjectPropertyScopeGlobal, &dsz, &def_out) == noErr && def_out != 0) {
                CFStringRef uid_ref = NULL;
                UInt32 usz = sizeof(uid_ref);
                if (cspa_get_prop(def_out, kAudioDevicePropertyDeviceUID,
                                  kAudioObjectPropertyScopeGlobal, &usz, &uid_ref) == noErr && uid_ref) {
                    out_uid = (__bridge_transfer NSString *)uid_ref;
                }
            }

            CATapDescription *desc = nil;
            if (mono != 0) {
                desc = [[CATapDescription alloc] initMonoMixdownOfProcesses:@[@(proc_obj)]];
            } else if (out_uid && out_uid.length > 0) {
                desc = [[CATapDescription alloc] initWithProcesses:@[@(proc_obj)] andDeviceUID:out_uid withStream:0];
            } else {
                desc = [[CATapDescription alloc] initStereoMixdownOfProcesses:@[@(proc_obj)]];
            }
            if (!desc) return -3;
            desc.exclusive = NO;
            desc.privateTap = NO;
            desc.muteBehavior = CATapUnmuted;
            desc.name = @"CSPA Synthetic Virtual Mic Tap";

            AudioObjectID tap = 0;
            if (AudioHardwareCreateProcessTap(desc, &tap) != noErr || tap == 0) {
                return -4;
            }

            NSString *virt_uid = [NSString stringWithUTF8String:uid_cstr];
            NSDictionary *agg_props = @{
                @kAudioAggregateDeviceNameKey: [NSString stringWithFormat:@"CSPA Virtual Mic (%@)", virt_uid],
                @kAudioAggregateDeviceUIDKey: virt_uid,
                @kAudioAggregateDeviceIsPrivateKey: @NO,
                @kAudioAggregateDeviceTapAutoStartKey: @YES,
                @kAudioAggregateDeviceTapListKey: @[@{
                    @kAudioSubTapUIDKey: [desc.UUID UUIDString],
                    @kAudioSubTapDriftCompensationKey: @NO
                }]
            };
            AudioObjectID agg = 0;
            if (AudioHardwareCreateAggregateDevice((__bridge CFDictionaryRef)agg_props, &agg) != noErr || agg == 0) {
                AudioHardwareDestroyProcessTap(tap);
                return -5;
            }
            for (int wait_i = 0; wait_i < 60; ++wait_i) {
                uint32_t obj_chk = 0, in_chk = 0, out_chk = 0, r_chk = 0, tr_chk = 0;
                if (cspa_mac_classify_device_uid(uid_cstr, &obj_chk, &in_chk, &out_chk, &r_chk, &tr_chk) == 0 &&
                    obj_chk != 0 && in_chk > 0) {
                    break;
                }
                usleep(5000);
            }

            CspaTestVirtualMic *vm = (CspaTestVirtualMic *)calloc(1, sizeof(CspaTestVirtualMic));
            vm->tap = tap;
            vm->aggregate = agg;
            *out_handle = vm;
            return 0;
        }
        return -12;
    }
}

int cspa_mac_destroy_test_virtual_mic(void *handle) {
    @autoreleasepool {
        if (!handle) return 0;
        CspaTestVirtualMic *vm = (CspaTestVirtualMic *)handle;
        int rc = 0;
        if (vm->aggregate) {
            if (AudioHardwareDestroyAggregateDevice(vm->aggregate) != noErr) rc = -1;
            vm->aggregate = 0;
        }
        if (vm->tap) {
            if (@available(macOS 14.2, *)) {
                if (AudioHardwareDestroyProcessTap(vm->tap) != noErr) rc = -2;
            }
            vm->tap = 0;
        }
        free(vm);
        return rc;
    }
}
#endif

typedef void (*CspaMacDeviceChangeCallback)(void *user_data);

typedef struct {
    CspaMacDeviceChangeCallback callback;
    void *user_data;
    uint32_t registered_default;
    uint32_t registered_default_input;
    uint32_t registered_devices;
    uint32_t registered_process_list;
} CspaMacPropertyListenerSession;

static OSStatus cspa_mac_property_listener_proc(
    AudioObjectID inObjectID,
    UInt32 inNumberAddresses,
    const AudioObjectPropertyAddress *inAddresses,
    void *inClientData) {
    (void)inObjectID;
    (void)inNumberAddresses;
    (void)inAddresses;
    CspaMacPropertyListenerSession *sess = (CspaMacPropertyListenerSession *)inClientData;
    if (sess && sess->callback) {
        sess->callback(sess->user_data);
    }
    return noErr;
}

int cspa_mac_register_device_listener(CspaMacDeviceChangeCallback callback,
                                      void *user_data,
                                      void **out_handle) {
    if (!callback || !out_handle) return -1;
    *out_handle = NULL;
    CspaMacPropertyListenerSession *sess =
        (CspaMacPropertyListenerSession *)calloc(1, sizeof(CspaMacPropertyListenerSession));
    if (!sess) return -2;
    sess->callback = callback;
    sess->user_data = user_data;

    AudioObjectPropertyAddress def_addr = {
        kAudioHardwarePropertyDefaultOutputDevice,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectAddPropertyListener(kAudioObjectSystemObject, &def_addr,
                                       cspa_mac_property_listener_proc, sess) == noErr) {
        sess->registered_default = 1u;
    }

    AudioObjectPropertyAddress def_in_addr = {
        kAudioHardwarePropertyDefaultInputDevice,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectAddPropertyListener(kAudioObjectSystemObject, &def_in_addr,
                                       cspa_mac_property_listener_proc, sess) == noErr) {
        sess->registered_default_input = 1u;
    }

    AudioObjectPropertyAddress devs_addr = {
        kAudioHardwarePropertyDevices,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectAddPropertyListener(kAudioObjectSystemObject, &devs_addr,
                                       cspa_mac_property_listener_proc, sess) == noErr) {
        sess->registered_devices = 1u;
    }

    AudioObjectPropertyAddress procs_addr = {
        kAudioHardwarePropertyProcessObjectList,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectAddPropertyListener(kAudioObjectSystemObject, &procs_addr,
                                       cspa_mac_property_listener_proc, sess) == noErr) {
        sess->registered_process_list = 1u;
    }

    *out_handle = sess;
    return 0;
}

int cspa_mac_unregister_device_listener(void *handle) {
    if (!handle) return 0;
    CspaMacPropertyListenerSession *sess = (CspaMacPropertyListenerSession *)handle;
    sess->callback = NULL;
    if (sess->registered_default) {
        AudioObjectPropertyAddress def_addr = {
            kAudioHardwarePropertyDefaultOutputDevice,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain
        };
        AudioObjectRemovePropertyListener(kAudioObjectSystemObject, &def_addr,
                                          cspa_mac_property_listener_proc, sess);
    }
    if (sess->registered_default_input) {
        AudioObjectPropertyAddress def_in_addr = {
            kAudioHardwarePropertyDefaultInputDevice,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain
        };
        AudioObjectRemovePropertyListener(kAudioObjectSystemObject, &def_in_addr,
                                          cspa_mac_property_listener_proc, sess);
    }
    if (sess->registered_devices) {
        AudioObjectPropertyAddress devs_addr = {
            kAudioHardwarePropertyDevices,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain
        };
        AudioObjectRemovePropertyListener(kAudioObjectSystemObject, &devs_addr,
                                          cspa_mac_property_listener_proc, sess);
    }
    if (sess->registered_process_list) {
        AudioObjectPropertyAddress procs_addr = {
            kAudioHardwarePropertyProcessObjectList,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain
        };
        AudioObjectRemovePropertyListener(kAudioObjectSystemObject, &procs_addr,
                                          cspa_mac_property_listener_proc, sess);
    }
    free(sess);
    return 0;
}

typedef struct {
    int kq;
    uint32_t tracked_pid;
} CspaMacProcExitMonitor;

int cspa_mac_open_proc_exit_monitor(uint32_t pid, void **out_handle) {
    if (!out_handle) return -1;
    *out_handle = NULL;
    int kq = kqueue();
    if (kq < 0) return -2;

    struct kevent user_ev;
    EV_SET(&user_ev, 1, EVFILT_USER, EV_ADD | EV_CLEAR, 0, 0, NULL);
    if (kevent(kq, &user_ev, 1, NULL, 0, NULL) < 0) {
        close(kq);
        return -3;
    }

    CspaMacProcExitMonitor *mon =
        (CspaMacProcExitMonitor *)calloc(1, sizeof(CspaMacProcExitMonitor));
    if (!mon) {
        close(kq);
        return -4;
    }
    mon->kq = kq;
    mon->tracked_pid = 0;

    if (pid != 0) {
        struct kevent proc_ev;
        EV_SET(&proc_ev, (uintptr_t)pid, EVFILT_PROC, EV_ADD | EV_ONESHOT, NOTE_EXIT, 0, NULL);
        if (kevent(kq, &proc_ev, 1, NULL, 0, NULL) == 0) {
            mon->tracked_pid = pid;
        } else {
            struct kevent trig;
            EV_SET(&trig, 1, EVFILT_USER, 0, NOTE_TRIGGER, 0, NULL);
            (void)kevent(kq, &trig, 1, NULL, 0, NULL);
        }
    }
    *out_handle = mon;
    return 0;
}

int cspa_mac_update_proc_exit_monitor_pid(void *handle, uint32_t pid) {
    if (!handle) return -1;
    CspaMacProcExitMonitor *mon = (CspaMacProcExitMonitor *)handle;
    if (mon->kq < 0) return -1;

    if (mon->tracked_pid != 0 && mon->tracked_pid != pid) {
        struct kevent del_ev;
        EV_SET(&del_ev, (uintptr_t)mon->tracked_pid, EVFILT_PROC, EV_DELETE, 0, 0, NULL);
        (void)kevent(mon->kq, &del_ev, 1, NULL, 0, NULL);
        mon->tracked_pid = 0;
    }
    if (pid != 0 && mon->tracked_pid != pid) {
        struct kevent add_ev;
        EV_SET(&add_ev, (uintptr_t)pid, EVFILT_PROC, EV_ADD | EV_ONESHOT, NOTE_EXIT, 0, NULL);
        if (kevent(mon->kq, &add_ev, 1, NULL, 0, NULL) == 0) {
            mon->tracked_pid = pid;
        }
    }
    struct kevent trig;
    EV_SET(&trig, 1, EVFILT_USER, 0, NOTE_TRIGGER, 0, NULL);
    (void)kevent(mon->kq, &trig, 1, NULL, 0, NULL);
    return 0;
}

int cspa_mac_wait_proc_exit_or_wake(void *handle) {
    if (!handle) return -1;
    CspaMacProcExitMonitor *mon = (CspaMacProcExitMonitor *)handle;
    if (mon->kq < 0) return -1;
    for (;;) {
        struct kevent out_ev;
        int rc = kevent(mon->kq, NULL, 0, &out_ev, 1, NULL);
        if (rc < 0) {
            if (errno == EINTR) continue;
            return -1;
        }
        if (rc == 0) continue;
        if (out_ev.filter == EVFILT_PROC) {
            mon->tracked_pid = 0;
            return 1;
        }
        return 0;
    }
}

int cspa_mac_wake_proc_exit_monitor(void *handle) {
    if (!handle) return -1;
    CspaMacProcExitMonitor *mon = (CspaMacProcExitMonitor *)handle;
    if (mon->kq < 0) return -1;
    struct kevent trig;
    EV_SET(&trig, 1, EVFILT_USER, 0, NOTE_TRIGGER, 0, NULL);
    return kevent(mon->kq, &trig, 1, NULL, 0, NULL) == 0 ? 0 : -1;
}

int cspa_mac_close_proc_exit_monitor(void *handle) {
    if (!handle) return 0;
    CspaMacProcExitMonitor *mon = (CspaMacProcExitMonitor *)handle;
    if (mon->kq >= 0) {
        close(mon->kq);
        mon->kq = -1;
    }
    free(mon);
    return 0;
}
