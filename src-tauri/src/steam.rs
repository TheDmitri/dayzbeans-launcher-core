//! Steam integration via dynamic loading of the flat `steam_api` C library —
//! the port of `steam-service.ts` on top of `libsteam_api.so` /
//! `steam_api64.dll` / `libsteam_api.dylib` (the binaries steamworks.js ships).
//!
//! Async calls (UGC queries, subscribe) return a `SteamAPICall_t`; the flat
//! API's `ISteamUtils::IsAPICallCompleted`/`GetAPICallResult` poll their result
//! payload — no C++ callback registration needed.
//!
//! `SteamService` owns everything behind a Mutex: the API is not thread-safe
//! and expects serialized calls.

#![allow(non_snake_case)]
#![allow(clippy::missing_safety_doc)]

use launcher_core::process::NoWindow;
use std::ffi::{c_char, CStr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use libloading::Library;
use serde_json::{json, Value};

use launcher_core::mods::item_state;
use launcher_core::tracker::ModUpdateTracker;
use launcher_core::vdf::DAYZ_APP_ID;

// ---------------------------------------------------------------------------
// Function pointer types — flat API: first arg is the interface "self".
// ---------------------------------------------------------------------------

type FnInitFlat = unsafe extern "C" fn(*mut u8) -> i32;
type FnVoid0 = unsafe extern "C" fn();
type FnIsSteamRunning = unsafe extern "C" fn() -> bool;
type FnManualDispatchInit = unsafe extern "C" fn();
type FnGetHSteamPipe = unsafe extern "C" fn() -> i32;
type FnMdRunFrame = unsafe extern "C" fn(i32);
type FnMdFreeLast = unsafe extern "C" fn(i32);
type FnMdGetNext = unsafe extern "C" fn(i32, *mut CallbackMsg) -> bool;
type FnMdGetCallResult =
    unsafe extern "C" fn(i32, u64, *mut u8, i32, i32, *mut bool) -> bool;

/// CallbackMsg_t (isteamclient.h): { HSteamUser, iCallback, pubParam, cubParam }
#[repr(C)]
struct CallbackMsg {
    steam_pipe: i32,
    callback: i32,
    param: *mut u8,
    param_size: i32,
}
type FnAccessor = unsafe extern "C" fn() -> isize;

type FnGetNumSubscribed = unsafe extern "C" fn(isize) -> u32;
type FnGetSubscribed = unsafe extern "C" fn(isize, *mut u64, u32) -> u32;
type FnGetItemState = unsafe extern "C" fn(isize, u64) -> u32;
type FnGetItemInstallInfo = unsafe extern "C" fn(isize, u64, *mut u64, *mut u8, u32, *mut u32) -> bool;
type FnGetItemDownloadInfo = unsafe extern "C" fn(isize, u64, *mut u64, *mut u64) -> bool;
type FnDownloadItem = unsafe extern "C" fn(isize, u64, bool) -> bool;
type FnIdToCall = unsafe extern "C" fn(isize, u64) -> u64;
type FnCreateDetails = unsafe extern "C" fn(isize, *const u64, u32) -> u64;
type FnSendQuery = unsafe extern "C" fn(isize, u64) -> u64;
type FnGetQueryResult = unsafe extern "C" fn(isize, u64, u32, *mut u8) -> bool;
type FnGetQueryPreviewURL = unsafe extern "C" fn(isize, u64, u32, *mut u8, u32) -> bool;
type FnGetQueryStat = unsafe extern "C" fn(isize, u64, u32, i32, *mut u64) -> bool;
type FnReleaseQuery = unsafe extern "C" fn(isize, u64) -> bool;


type FnGetSteamID = unsafe extern "C" fn(isize) -> u64;
type FnGetLevel = unsafe extern "C" fn(isize) -> i32;
type FnGetPersonaName = unsafe extern "C" fn(isize) -> *const c_char;
type FnGetFriendCount = unsafe extern "C" fn(isize, i32) -> i32;
type FnGetFriendByIndex = unsafe extern "C" fn(isize, i32, i32) -> u64;
type FnGetFriendPersonaName = unsafe extern "C" fn(isize, u64) -> *const c_char;
type FnGetFriendGamePlayed = unsafe extern "C" fn(isize, u64, *mut u8) -> bool;
type FnGetFriendAvatar = unsafe extern "C" fn(isize, u64) -> i32;
type FnRequestUserInformation = unsafe extern "C" fn(isize, u64, bool) -> bool;
type FnGetImageSize = unsafe extern "C" fn(isize, i32, *mut u32, *mut u32) -> bool;
type FnGetImageRGBA = unsafe extern "C" fn(isize, i32, *mut u8, i32) -> bool;

/// k_EFriendFlagImmediate: real friends, not people met in a game or clan members.
const FRIEND_FLAG_IMMEDIATE: i32 = 0x04;

/// FriendGameInfo_t: { CGameID gameID; uint32 gameIP; uint16 gamePort;
/// uint16 queryPort; CSteamID lobby } — 24 bytes, same offsets under both
/// packings since every field already sits on its natural alignment.
const FRIEND_GAME_INFO_SIZE: usize = 24;

/// Callback ids (k_iCallback) of the call results we wait on.
const CB_UGC_QUERY_COMPLETED: i32 = 3401;
const CB_SUBSCRIBE_RESULT: i32 = 1313;
const CB_UNSUBSCRIBE_RESULT: i32 = 1315;

/// SteamUGCDetails_t field offsets (SDK 1.5x). The Steam headers pack their
/// structs to 8 bytes on Windows and to 4 bytes on Linux/macOS
/// (VALVE_CALLBACK_PACK_LARGE vs _SMALL), so every field after the first u64
/// that follows a 4-aligned offset sits 4 bytes earlier off Windows:
/// m_ulSteamIDOwner lands on 8160 (pack 8) or 8156 (pack 4) after the 8000-byte
/// description that ends at 8153, and m_hFile on 9216 or 9208 after the tags.
mod details {
    pub const BUF_SIZE: usize = 16384;
    pub const PUBLISHED_FILE_ID: usize = 0; // u64
    #[allow(dead_code)]
    pub const RESULT: usize = 8; // i32
    pub const TITLE: usize = 24; // char[129]
    pub const DESCRIPTION: usize = 153; // char[8000]

    /// Offset shift for everything after m_ulSteamIDOwner.
    #[cfg(windows)]
    const P1: usize = 0;
    #[cfg(not(windows))]
    const P1: usize = 4;
    /// Offset shift for everything after m_hFile (both u64 realignments).
    #[cfg(windows)]
    const P2: usize = 0;
    #[cfg(not(windows))]
    const P2: usize = 8;

    pub const TIME_CREATED: usize = 8168 - P1; // u32
    pub const TIME_UPDATED: usize = 8172 - P1; // u32
    pub const VISIBILITY: usize = 8180 - P1; // i32
    pub const BANNED: usize = 8184 - P1; // u8
    pub const ACCEPTED_FOR_USE: usize = 8185 - P1; // u8
    pub const TAGS: usize = 8187 - P1; // char[1025]
    #[allow(dead_code)]
    pub const FILE_NAME: usize = 9232 - P2; // char[260]
    pub const FILE_SIZE: usize = 9492 - P2; // i32
    #[allow(dead_code)]
    pub const URL: usize = 9500 - P2; // char[256]

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Recompute the layout from the field list with the platform's
        /// packing — the hard-coded offsets above must agree with it.
        #[test]
        fn offsets_follow_the_platform_packing() {
            let pack = if cfg!(windows) { 8 } else { 4 };
            let align = |off: usize, size: usize| {
                let a = size.min(pack);
                off.div_ceil(a) * a
            };
            let mut off = 0usize;
            let mut field = |size: usize, count: usize| {
                off = align(off, size);
                let at = off;
                off += size * count;
                at
            };
            assert_eq!(field(8, 1), PUBLISHED_FILE_ID);
            assert_eq!(field(4, 1), RESULT);
            field(4, 1); // m_eFileType
            field(4, 1); // m_nCreatorAppID
            field(4, 1); // m_nConsumerAppID
            assert_eq!(field(1, 129), TITLE);
            assert_eq!(field(1, 8000), DESCRIPTION);
            field(8, 1); // m_ulSteamIDOwner
            assert_eq!(field(4, 1), TIME_CREATED);
            assert_eq!(field(4, 1), TIME_UPDATED);
            field(4, 1); // m_rtimeAddedToUserList
            assert_eq!(field(4, 1), VISIBILITY);
            assert_eq!(field(1, 1), BANNED);
            assert_eq!(field(1, 1), ACCEPTED_FOR_USE);
            field(1, 1); // m_bTagsTruncated
            assert_eq!(field(1, 1025), TAGS);
            field(8, 1); // m_hFile
            field(8, 1); // m_hPreviewFile
            assert_eq!(field(1, 260), FILE_NAME);
            assert_eq!(field(4, 1), FILE_SIZE);
            field(4, 1); // m_nPreviewFileSize
            assert_eq!(field(1, 256), URL);
        }
    }
}

/// SteamUGCQueryCompleted_t
mod ugc_completed {
    pub const BUF_SIZE: usize = 512;
    #[allow(dead_code)]
    pub const HANDLE: usize = 0; // u64
    pub const RESULT: usize = 8; // i32
    pub const NUM_RESULTS: usize = 12; // u32
}

/// RemoteStorage(Subscribe|Unsubscribe)PublishedFileResult_t
mod sub_result {
    pub const BUF_SIZE: usize = 64;
    pub const RESULT: usize = 0; // i32
    /// u64 after an i32: 8 under pack 8 (Windows), 4 under pack 4.
    #[allow(dead_code)]
    pub const FILE_ID: usize = if cfg!(windows) { 8 } else { 4 };
}

/// EItemStatistic indices used for the statistics block.
mod stat {
    pub const NUM_SUBSCRIPTIONS: i32 = 0;
    pub const NUM_FAVORITES: i32 = 1;
    pub const NUM_FOLLOWERS: i32 = 2;
    /// k_EItemStatistic_NumUniqueWebsiteViews (7 is ReportScore).
    pub const NUM_UNIQUE_WEBSITE_VIEWS: i32 = 6;
}

fn steam_api_filename() -> &'static str {
    if cfg!(windows) {
        "steam_api64.dll"
    } else if cfg!(target_os = "macos") {
        "libsteam_api.dylib"
    } else {
        "libsteam_api.so"
    }
}

/// Where candidate steam_api binaries live: next to the exe, the bundled
/// resource dir, the dev checkout's node_modules, and the Steam SDK cache.
pub fn library_candidates(data_dir: &Path, resource_dir: Option<&Path>) -> Vec<PathBuf> {
    let name = steam_api_filename();
    let mut out = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            out.push(dir.join(name));
            out.push(dir.join("..").join("lib").join(name));
        }
    }
    if let Some(r) = resource_dir {
        out.push(r.join(name));
        out.push(r.join("resources").join(name));
    }
    // Release loads from the exe and resource dirs only. `data_dir` is
    // user-writable (same-uid malware could plant a DLL there and have the
    // launcher load it) and the node_modules paths only exist in a dev
    // checkout — both stay debug-only. A release build whose bundled resource
    // is missing fails init with a native-module diagnostic rather than
    // quietly loading something it found next to the config.
    if cfg!(debug_assertions) {
        out.push(data_dir.join(name));
        for base in ["node_modules/steamworks.js", "../node_modules/steamworks.js"] {
            for plat in ["linux64", "win64", "osx"] {
                out.push(PathBuf::from(base).join("dist").join(plat).join(name));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Loaded library + fn pointers
// ---------------------------------------------------------------------------

struct Api {
    init_flat: FnInitFlat,
    shutdown: FnVoid0,
    run_callbacks: FnVoid0,
    md_init: FnManualDispatchInit,
    get_pipe: FnGetHSteamPipe,
    md_run_frame: FnMdRunFrame,
    md_get_next: FnMdGetNext,
    md_free_last: FnMdFreeLast,
    md_call_result: FnMdGetCallResult,
    is_steam_running: FnIsSteamRunning,
    steam_ugc: FnAccessor,
    steam_user: FnAccessor,
    steam_friends: FnAccessor,
    steam_utils: FnAccessor,
    get_num_subscribed: FnGetNumSubscribed,
    get_subscribed: FnGetSubscribed,
    get_item_state: FnGetItemState,
    get_item_install_info: FnGetItemInstallInfo,
    get_item_download_info: FnGetItemDownloadInfo,
    download_item: FnDownloadItem,
    subscribe_item: FnIdToCall,
    unsubscribe_item: FnIdToCall,
    create_query_details: FnCreateDetails,
    send_query: FnSendQuery,
    get_query_result: FnGetQueryResult,
    get_query_preview_url: FnGetQueryPreviewURL,
    get_query_stat: FnGetQueryStat,
    release_query: FnReleaseQuery,
    get_steam_id: FnGetSteamID,
    get_level: FnGetLevel,
    get_persona_name: FnGetPersonaName,
    get_friend_count: FnGetFriendCount,
    get_friend_by_index: FnGetFriendByIndex,
    get_friend_persona_name: FnGetFriendPersonaName,
    get_friend_game_played: FnGetFriendGamePlayed,
    get_medium_friend_avatar: FnGetFriendAvatar,
    request_user_information: FnRequestUserInformation,
    get_image_size: FnGetImageSize,
    get_image_rgba: FnGetImageRGBA,
}

fn sym<T: Copy>(lib: &Library, name: &str) -> Result<T, String> {
    unsafe { lib.get::<T>(name.as_bytes()).map(|s| *s).map_err(|e| format!("{name}: {e}")) }
}

/// Tell libsteam_api which app this process is — SteamAPI_Init honours the
/// SteamAppId variable before any steam_appid.txt in the working directory.
/// Must run before the first thread is spawned: setenv is not thread-safe.
/// Child processes must not inherit it (join.rs removes it for the game).
pub fn set_process_app_id() {
    std::env::set_var("SteamAppId", DAYZ_APP_ID);
    std::env::set_var("SteamGameId", DAYZ_APP_ID);
}

// ---------------------------------------------------------------------------
// Live client
// ---------------------------------------------------------------------------

/// A live Steam session: loaded library + resolved interface pointers.
/// All calls must run under the service Mutex — Steam serializes them anyway.
pub struct NativeClient {
    api: Api,
    /// This process's user pipe — every manual-dispatch call needs it.
    pipe: i32,
    // ManuallyDrop: the mapping must outlive the process — the pump thread
    // may still be mid-tick while fields drop at exit; never dlclose.
    _lib: std::mem::ManuallyDrop<Library>,
    ugc: isize,
    user: isize,
    friends: isize,
    utils: isize,
}

unsafe impl Send for NativeClient {}

impl NativeClient {
    /// Load + init. The Electron version wrote steam_appid.txt into userData,
    /// set SteamAppId/SteamGameId and chdir'd there around the call — same.
    pub fn init(lib_path: &Path, data_dir: &Path) -> Result<Self, String> {
        let lib = unsafe { Library::new(lib_path) }
            .map_err(|e| format!("{}: {e}", lib_path.display()))?;
        let api = Api {
            init_flat: sym(&lib, "SteamAPI_InitFlat")?,
            shutdown: sym(&lib, "SteamAPI_Shutdown")?,
            run_callbacks: sym(&lib, "SteamAPI_RunCallbacks")?,
            md_init: sym(&lib, "SteamAPI_ManualDispatch_Init")?,
            get_pipe: sym(&lib, "SteamAPI_GetHSteamPipe")?,
            md_run_frame: sym(&lib, "SteamAPI_ManualDispatch_RunFrame")?,
            md_get_next: sym(&lib, "SteamAPI_ManualDispatch_GetNextCallback")?,
            md_free_last: sym(&lib, "SteamAPI_ManualDispatch_FreeLastCallback")?,
            md_call_result: sym(&lib, "SteamAPI_ManualDispatch_GetAPICallResult")?,
            is_steam_running: sym(&lib, "SteamAPI_IsSteamRunning")?,
            steam_ugc: sym(&lib, "SteamAPI_SteamUGC_v020")?,
            steam_user: sym(&lib, "SteamAPI_SteamUser_v023")?,
            steam_friends: sym(&lib, "SteamAPI_SteamFriends_v017")?,
            steam_utils: sym(&lib, "SteamAPI_SteamUtils_v010")?,
            get_num_subscribed: sym(&lib, "SteamAPI_ISteamUGC_GetNumSubscribedItems")?,
            get_subscribed: sym(&lib, "SteamAPI_ISteamUGC_GetSubscribedItems")?,
            get_item_state: sym(&lib, "SteamAPI_ISteamUGC_GetItemState")?,
            get_item_install_info: sym(&lib, "SteamAPI_ISteamUGC_GetItemInstallInfo")?,
            get_item_download_info: sym(&lib, "SteamAPI_ISteamUGC_GetItemDownloadInfo")?,
            download_item: sym(&lib, "SteamAPI_ISteamUGC_DownloadItem")?,
            subscribe_item: sym(&lib, "SteamAPI_ISteamUGC_SubscribeItem")?,
            unsubscribe_item: sym(&lib, "SteamAPI_ISteamUGC_UnsubscribeItem")?,
            create_query_details: sym(&lib, "SteamAPI_ISteamUGC_CreateQueryUGCDetailsRequest")?,
            send_query: sym(&lib, "SteamAPI_ISteamUGC_SendQueryUGCRequest")?,
            get_query_result: sym(&lib, "SteamAPI_ISteamUGC_GetQueryUGCResult")?,
            get_query_preview_url: sym(&lib, "SteamAPI_ISteamUGC_GetQueryUGCPreviewURL")?,
            get_query_stat: sym(&lib, "SteamAPI_ISteamUGC_GetQueryUGCStatistic")?,
            release_query: sym(&lib, "SteamAPI_ISteamUGC_ReleaseQueryUGCRequest")?,
            get_steam_id: sym(&lib, "SteamAPI_ISteamUser_GetSteamID")?,
            get_level: sym(&lib, "SteamAPI_ISteamUser_GetPlayerSteamLevel")?,
            get_persona_name: sym(&lib, "SteamAPI_ISteamFriends_GetPersonaName")?,
            get_friend_count: sym(&lib, "SteamAPI_ISteamFriends_GetFriendCount")?,
            get_friend_by_index: sym(&lib, "SteamAPI_ISteamFriends_GetFriendByIndex")?,
            get_friend_persona_name: sym(&lib, "SteamAPI_ISteamFriends_GetFriendPersonaName")?,
            get_friend_game_played: sym(&lib, "SteamAPI_ISteamFriends_GetFriendGamePlayed")?,
            get_medium_friend_avatar: sym(&lib, "SteamAPI_ISteamFriends_GetMediumFriendAvatar")?,
            request_user_information: sym(&lib, "SteamAPI_ISteamFriends_RequestUserInformation")?,
            get_image_size: sym(&lib, "SteamAPI_ISteamUtils_GetImageSize")?,
            get_image_rgba: sym(&lib, "SteamAPI_ISteamUtils_GetImageRGBA")?,
        };

        // steam_appid.txt: written next to the config, never fatal.
        let appid_file = data_dir.join("steam_appid.txt");
        let needs_write = std::fs::read_to_string(&appid_file)
            .map(|s| s.trim() != DAYZ_APP_ID)
            .unwrap_or(true);
        if needs_write {
            let _ = std::fs::write(&appid_file, DAYZ_APP_ID);
        }

        // SteamAppId/SteamGameId are set once at process start
        // (set_process_app_id) — changing the environment or the working
        // directory here would race every other live thread (WebKit, tokio).
        let mut err_buf = [0u8; 1024];
        let result = unsafe { (api.init_flat)(err_buf.as_mut_ptr()) };
        // Manual dispatch AFTER init — same as steamworks.js: callbacks are
        // pulled by us (RunFrame + GetNextCallback on our thread) instead of
        // steamclient pushing to a per-thread pipe.
        if result == 0 {
            unsafe { (api.md_init)() };
        }

        if result != 0 {
            let msg = CStr::from_bytes_until_nul(&err_buf[..])
                .map(|c| c.to_string_lossy().into_owned())
                .unwrap_or_default();
            let stage = match result {
                1 => "FailedGeneric",
                2 => "NoSteamClient",
                3 => "VersionMismatch",
                _ => "Unknown",
            };
            return Err(format!("SteamAPI_InitFlat failed ({stage}): {msg}"));
        }

        let pipe = unsafe { (api.get_pipe)() };
        let client = unsafe {
            Self {
                pipe,
                ugc: (api.steam_ugc)(),
                user: (api.steam_user)(),
                friends: (api.steam_friends)(),
                utils: (api.steam_utils)(),
                api,
                _lib: std::mem::ManuallyDrop::new(lib),
            }
        };
        // Every method passes these as the C++ `self`: a null one would crash
        // the process on first use. InitFlat succeeded, so shut it down again
        // before reporting the failure.
        if client.ugc == 0 || client.utils == 0 || client.user == 0 || client.friends == 0 {
            client.shutdown();
            return Err("Steam came up but handed back null interface pointers".into());
        }
        Ok(client)
    }

    /// Pump the callback pipe in manual-dispatch mode: RunFrame pulls the
    /// wire pipe into memory, then GetNextCallback/FreeLastCallback drain the
    /// queue (we register no listeners, so callbacks are just released).
    /// Only ever called on the dedicated Steam thread.
    fn run_callbacks(&self) {
        unsafe {
            (self.api.md_run_frame)(self.pipe);
            let mut msg = CallbackMsg {
                steam_pipe: 0,
                callback: 0,
                param: std::ptr::null_mut(),
                param_size: 0,
            };
            while (self.api.md_get_next)(self.pipe, &mut msg) {
                (self.api.md_free_last)(self.pipe);
                msg = CallbackMsg {
                    steam_pipe: 0,
                    callback: 0,
                    param: std::ptr::null_mut(),
                    param_size: 0,
                };
            }
        }
    }

    /// Poll a SteamAPICall_t until its result payload lands. `expected_cb` is
    /// the k_iCallback id; `buf` receives the result struct. `cancel` stops
    /// the wait early (a join cancelled mid-subscribe).
    fn wait_call_result(
        &self,
        apicall: u64,
        expected_cb: i32,
        buf: &mut [u8],
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<(), String> {
        // k_uAPICallInvalid: Steam refused to start the call (offline, bad
        // handle) — no result will ever land, so don't poll out the timeout.
        if apicall == 0 {
            return Err("Steam would not start the API call (is Steam offline?)".into());
        }
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err("Steam API call cancelled".into());
            }
            // ManualDispatch_GetAPICallResult pulls the specific call's result
            // straight off the pipe — no dispatch needed — and also services
            // the wire pipe (this is what steamworks.js's waits rely on).
            let mut call_failed = false;
            let ok = unsafe {
                (self.api.md_call_result)(
                    self.pipe,
                    apicall,
                    buf.as_mut_ptr(),
                    buf.len() as i32,
                    expected_cb,
                    &mut call_failed,
                )
            };
            if call_failed {
                return Err("Steam API call failed".into());
            }
            if ok {
                return Ok(());
            }
            // Keep the pipe drained for unrelated callbacks while we wait.
            self.run_callbacks();
            if Instant::now() > deadline {
                return Err("Steam API call timed out".into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    // -- small raw-struct readers -------------------------------------------

    fn rd_u16(buf: &[u8], off: usize) -> u16 {
        u16::from_ne_bytes(buf[off..off + 2].try_into().unwrap_or_default())
    }
    fn rd_u32(buf: &[u8], off: usize) -> u32 {
        u32::from_ne_bytes(buf[off..off + 4].try_into().unwrap_or_default())
    }
    fn rd_i32(buf: &[u8], off: usize) -> i32 {
        i32::from_ne_bytes(buf[off..off + 4].try_into().unwrap_or_default())
    }
    fn rd_u64(buf: &[u8], off: usize) -> u64 {
        u64::from_ne_bytes(buf[off..off + 8].try_into().unwrap_or_default())
    }
    fn rd_cstr(buf: &[u8], off: usize, max: usize) -> String {
        let end = off + max;
        let slice = &buf[off..end.min(buf.len())];
        let nul = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
        String::from_utf8_lossy(&slice[..nul]).into_owned()
    }

    // -- user ----------------------------------------------------------------

    pub fn steam_id(&self) -> u64 {
        unsafe { (self.api.get_steam_id)(self.user) }
    }

    pub fn persona_name(&self) -> Option<String> {
        let ptr = unsafe { (self.api.get_persona_name)(self.friends) };
        if ptr.is_null() {
            None
        } else {
            Some(unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned())
        }
    }

    pub fn level(&self) -> i32 {
        unsafe { (self.api.get_level)(self.user) }
    }

    // -- friends -------------------------------------------------------------

    /// Steam friends playing DayZ right now, with the server each one is on
    /// when Steam knows it. A friend who hides their game details from
    /// friends is simply not in the list.
    pub fn friends_in_game(&self) -> Vec<FriendInGame> {
        let count = unsafe { (self.api.get_friend_count)(self.friends, FRIEND_FLAG_IMMEDIATE) };
        let mut out: Vec<FriendInGame> = (0..count.max(0))
            .filter_map(|i| {
                let id = unsafe {
                    (self.api.get_friend_by_index)(self.friends, i, FRIEND_FLAG_IMMEDIATE)
                };
                let mut info = [0u8; FRIEND_GAME_INFO_SIZE];
                let playing = unsafe {
                    (self.api.get_friend_game_played)(self.friends, id, info.as_mut_ptr())
                };
                if !playing {
                    return None;
                }
                let (ip, port, query_port) = Self::read_dayz_game(&info)?;
                let name_ptr = unsafe { (self.api.get_friend_persona_name)(self.friends, id) };
                let name = if name_ptr.is_null() {
                    String::new()
                } else {
                    unsafe { CStr::from_ptr(name_ptr) }.to_string_lossy().into_owned()
                };
                Some(FriendInGame { steam_id: id, name, ip, port, query_port })
            })
            .collect();
        out.sort_by_key(|f| f.name.to_lowercase());
        out
    }

    /// A friend's 64x64 avatar from the local Steam client: nothing goes over the
    /// network from here. None when the client has not loaded it yet (it is then
    /// asked to, so a later call finds it) or the friend has no avatar.
    pub fn friend_avatar(&self, id: u64) -> Option<FriendAvatar> {
        let image = unsafe { (self.api.get_medium_friend_avatar)(self.friends, id) };
        if image <= 0 {
            unsafe { (self.api.request_user_information)(self.friends, id, false) };
            return None;
        }
        let (mut width, mut height) = (0u32, 0u32);
        if !unsafe { (self.api.get_image_size)(self.utils, image, &mut width, &mut height) } {
            return None;
        }
        // Avatars are 64x64; anything far off is not an avatar we want to copy
        if width == 0 || height == 0 || width > 512 || height > 512 {
            return None;
        }
        let mut rgba = vec![0u8; (width * height * 4) as usize];
        let ok = unsafe {
            (self.api.get_image_rgba)(self.utils, image, rgba.as_mut_ptr(), rgba.len() as i32)
        };
        ok.then_some(FriendAvatar { width, height, rgba })
    }

    /// FriendGameInfo_t -> (server ip, game port, query port), or None when the
    /// friend is in another game. The ip is None in DayZ's menus.
    fn read_dayz_game(info: &[u8]) -> Option<(Option<String>, u16, u16)> {
        // A plain app's CGameID is its app id: type and mod bits are zero.
        let game_id = Self::rd_u64(info, 0);
        if game_id.to_string() != DAYZ_APP_ID {
            return None;
        }
        let ip = Self::rd_u32(info, 8);
        let ip = (ip != 0).then(|| std::net::Ipv4Addr::from(ip).to_string());
        Some((ip, Self::rd_u16(info, 12), Self::rd_u16(info, 14)))
    }

    // -- UGC -----------------------------------------------------------------


    pub fn subscribed_items(&self) -> Result<Vec<u64>, String> {
        let count = unsafe { (self.api.get_num_subscribed)(self.ugc) };
        if count == 0 {
            return Ok(Vec::new());
        }
        let mut items = vec![0u64; count as usize];
        let got = unsafe {
            (self.api.get_subscribed)(self.ugc, items.as_mut_ptr(), count)
        };
        items.truncate(got as usize);
        Ok(items)
    }

    pub fn item_state(&self, id: u64) -> u32 {
        unsafe { (self.api.get_item_state)(self.ugc, id) }
    }

    /// (sizeOnDisk, folder, timestamp) — folder may be "" on failure.
    pub fn install_info(&self, id: u64) -> Option<(u64, String, u32)> {
        let mut size: u64 = 0;
        let mut folder = [0u8; 1024];
        let mut ts: u32 = 0;
        let ok = unsafe {
            (self.api.get_item_install_info)(
                self.ugc,
                id,
                &mut size,
                folder.as_mut_ptr(),
                folder.len() as u32,
                &mut ts,
            )
        };
        ok.then(|| {
            let folder_str = Self::rd_cstr(&folder, 0, folder.len());
            (size, folder_str, ts)
        })
    }

    /// (bytesDownloaded, bytesTotal) while a download runs.
    pub fn download_info(&self, id: u64) -> Option<(u64, u64)> {
        let mut cur: u64 = 0;
        let mut total: u64 = 0;
        let ok = unsafe { (self.api.get_item_download_info)(self.ugc, id, &mut cur, &mut total) };
        ok.then_some((cur, total))
    }

    pub fn download(&self, id: u64, high_priority: bool) -> bool {
        unsafe { (self.api.download_item)(self.ugc, id, high_priority) }
    }

    /// Subscribe and wait for the call result (EResult).
    pub fn subscribe(&self, id: u64, timeout: Duration) -> Result<bool, String> {
        self.subscribe_cancellable(id, timeout, None)
    }

    /// `subscribe` that gives up as soon as `cancel` is set.
    pub fn subscribe_cancellable(
        &self,
        id: u64,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<bool, String> {
        let call = unsafe { (self.api.subscribe_item)(self.ugc, id) };
        let mut buf = [0u8; sub_result::BUF_SIZE];
        self.wait_call_result(call, CB_SUBSCRIBE_RESULT, &mut buf, timeout, cancel)?;
        Ok(Self::rd_i32(&buf, sub_result::RESULT) == 1) // k_EResultOK
    }

    pub fn unsubscribe(&self, id: u64, timeout: Duration) -> Result<bool, String> {
        let call = unsafe { (self.api.unsubscribe_item)(self.ugc, id) };
        let mut buf = [0u8; sub_result::BUF_SIZE];
        self.wait_call_result(call, CB_UNSUBSCRIBE_RESULT, &mut buf, timeout, None)?;
        Ok(Self::rd_i32(&buf, sub_result::RESULT) == 1)
    }

    /// workshop.getItems — one UGC details query per page, results parsed into
    /// (id, title, timeUpdated, full-details JSON).
    pub fn get_items(
        &self,
        ids: &[u64],
        timeout: Duration,
    ) -> Result<Vec<Option<Value>>, String> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let handle = unsafe { (self.api.create_query_details)(self.ugc, ids.as_ptr(), ids.len() as u32) };
        if handle == 0 || handle == u64::MAX {
            return Err("CreateQueryUGCDetailsRequest failed".into());
        }
        let call = unsafe { (self.api.send_query)(self.ugc, handle) };
        let mut buf = [0u8; ugc_completed::BUF_SIZE];
        let wait = self.wait_call_result(call, CB_UGC_QUERY_COMPLETED, &mut buf, timeout, None);
        if let Err(e) = wait {
            let _ = unsafe { (self.api.release_query)(self.ugc, handle) };
            return Err(e);
        }

        let eresult = Self::rd_i32(&buf, ugc_completed::RESULT);
        if eresult != 1 {
            let _ = unsafe { (self.api.release_query)(self.ugc, handle) };
            return Err(format!("UGC query failed (eresult {eresult})"));
        }
        let num = Self::rd_u32(&buf, ugc_completed::NUM_RESULTS) as usize;

        let mut out = Vec::with_capacity(num);
        let mut details_buf = vec![0u8; details::BUF_SIZE];
        for i in 0..num {
            let ok = unsafe {
                (self.api.get_query_result)(self.ugc, handle, i as u32, details_buf.as_mut_ptr())
            };
            if !ok {
                out.push(None);
                continue;
            }
            let id = Self::rd_u64(&details_buf, details::PUBLISHED_FILE_ID);
            let title = Self::rd_cstr(&details_buf, details::TITLE, 129);
            let description = Self::rd_cstr(&details_buf, details::DESCRIPTION, 8000);
            let time_created = Self::rd_u32(&details_buf, details::TIME_CREATED);
            let time_updated = Self::rd_u32(&details_buf, details::TIME_UPDATED);
            let visibility = Self::rd_i32(&details_buf, details::VISIBILITY);
            let banned = details_buf[details::BANNED] != 0;
            let accepted = details_buf[details::ACCEPTED_FOR_USE] != 0;
            let tags: Vec<String> = Self::rd_cstr(&details_buf, details::TAGS, 1025)
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            let file_size = file_size_from_raw(Self::rd_i32(&details_buf, details::FILE_SIZE));

            let mut preview = [0u8; 1024];
            let preview_url = unsafe {
                (self.api.get_query_preview_url)(
                    self.ugc,
                    handle,
                    i as u32,
                    preview.as_mut_ptr(),
                    preview.len() as u32,
                )
            }
            .then(|| Self::rd_cstr(&preview, 0, preview.len()))
            .unwrap_or_default();

            let stat = |which: i32| -> u64 {
                let mut v = 0u64;
                unsafe {
                    (self.api.get_query_stat)(self.ugc, handle, i as u32, which, &mut v);
                }
                v
            };

            out.push(Some(json!({
                "publishedFileId": id.to_string(),
                "title": title,
                "description": description,
                "timeCreated": time_created,
                "timeUpdated": time_updated,
                "fileSize": file_size,
                "tags": tags,
                "previewUrl": preview_url,
                "visibility": visibility,
                "banned": banned,
                "acceptedForUse": accepted,
                "statistics": {
                    "numSubscriptions": stat(stat::NUM_SUBSCRIPTIONS),
                    "numFavorites": stat(stat::NUM_FAVORITES),
                    "numFollowers": stat(stat::NUM_FOLLOWERS),
                    "numUniqueWebsiteViews": stat(stat::NUM_UNIQUE_WEBSITE_VIEWS),
                },
            })));
        }
        let _ = unsafe { (self.api.release_query)(self.ugc, handle) };
        Ok(out)
    }

    /// getItem — one-item details query.
    pub fn get_item(&self, id: u64, timeout: Duration) -> Result<Option<Value>, String> {
        Ok(self.get_items(&[id], timeout)?.into_iter().next().flatten())
    }
}

/// m_nFileSize is an int32 Steam fills from an unsigned size: a file past
/// 2 GiB reads negative, and `as u64` would sign-extend it to ~16 EiB.
fn file_size_from_raw(raw: i32) -> u64 {
    raw as u32 as u64
}

// ---------------------------------------------------------------------------
// Service — init state + diagnostics + the tracker the freshness logic needs
// ---------------------------------------------------------------------------

/// A Steam friend in DayZ (`friends_in_game`).
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FriendInGame {
    pub steam_id: u64,
    pub name: String,
    /// The server's address, None while the friend sits in DayZ's menus.
    pub ip: Option<String>,
    pub port: u16,
    pub query_port: u16,
}

/// A friend's avatar as raw RGBA pixels (`friend_avatar`).
#[derive(Debug, Clone, PartialEq)]
pub struct FriendAvatar {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SteamInitFailure {
    pub stage: String,
    pub message: String,
    pub at: u64,
    pub attempts: u32,
}

/// Messages for the dedicated Steam thread. Every steam_api call — API and
/// RunCallbacks alike — must happen on ONE thread: steamclient creates a
/// per-thread callback pipe, so calls from pool threads leave pipes that
/// stall ("fatal stalled cross-thread pipe"). Same model as steamworks.js,
/// where every call ran on Node's single thread.
enum SteamMsg {
    Init { lib_path: PathBuf, reply: std::sync::mpsc::Sender<Result<(), String>> },
    /// The e2e harness's fake Steam instead of libsteam_api (debug builds only).
    #[cfg(debug_assertions)]
    InitFake { fake: std::sync::Arc<crate::e2e::FakeSteam>, reply: std::sync::mpsc::Sender<Result<(), String>> },
    Job(Box<dyn FnOnce(&SteamClient) + Send + 'static>),
    /// Shut Steam down, then acknowledge so the exit path can wait for it.
    Shutdown(std::sync::mpsc::Sender<()>),
}

pub struct SteamService {
    /// Sender to the dedicated Steam thread — present once first init is tried.
    tx: Mutex<Option<std::sync::mpsc::Sender<SteamMsg>>>,
    /// Shared with the Steam thread: it flips this to false when Steam itself
    /// exits mid-session (see `steam_thread_main`), so the service stops
    /// claiming a client it no longer has and `ensure_initialized`'s retry
    /// path can re-initialize when Steam comes back.
    initialized: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// steam_api library path (resolved lazily on first init).
    lib_path: Mutex<Option<PathBuf>>,
    data_dir: PathBuf,
    resource_dir: Option<PathBuf>,
    last_failure: Mutex<Option<SteamInitFailure>>,
    attempts: Mutex<u32>,
    last_init_attempt: Mutex<u64>,
    /// An init is running: other callers report "not yet" instead of queueing
    /// behind it for up to INIT_REPLY_TIMEOUT.
    init_in_progress: AtomicBool,
    /// Steam Community avatar URL — fetched once per session like Electron.
    avatar_url: std::sync::Arc<Mutex<Option<String>>>,
    avatar_fetch_started: std::sync::atomic::AtomicBool,
    /// A failed `Open`-style load is remembered so probes stay cheap.
    pub tracker: ModUpdateTracker,
}

const INIT_RETRY_COOLDOWN_MS: u64 = 3000;
/// `with_client` job claim states.
const JOB_PENDING: u8 = 0;
const JOB_RUNNING: u8 = 1;
const JOB_ABANDONED: u8 = 2;
/// How long an init waits for the Steam thread's reply.
const INIT_REPLY_TIMEOUT: Duration = Duration::from_secs(60);
/// Longest a `with_client` caller waits for its job: above the longest
/// legitimate job (a 60 s subscribe wait, a 30 s query plus queueing).
const JOB_REPLY_TIMEOUT: Duration = Duration::from_secs(90);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl SteamService {
    pub fn new(data_dir: PathBuf, resource_dir: Option<PathBuf>) -> Self {
        Self {
            tx: Mutex::new(None),
            initialized: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            lib_path: Mutex::new(None),
            data_dir,
            resource_dir,
            last_failure: Mutex::new(None),
            attempts: Mutex::new(0),
            last_init_attempt: Mutex::new(0),
            init_in_progress: AtomicBool::new(false),
            avatar_url: std::sync::Arc::new(Mutex::new(None)),
            avatar_fetch_started: std::sync::atomic::AtomicBool::new(false),
            tracker: ModUpdateTracker::new(),
        }
    }

    fn record_failure(&self, stage: &str, message: String) {
        let attempts = *self.attempts.lock().unwrap_or_else(|e| e.into_inner());
        *self.last_failure.lock().unwrap_or_else(|e| e.into_inner()) = Some(SteamInitFailure {
            stage: stage.to_string(),
            message,
            at: now_ms(),
            attempts,
        });
    }

    pub fn last_failure(&self) -> Option<SteamInitFailure> {
        self.last_failure.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn is_initialized(&self) -> bool {
        self.initialized.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// initializeSteam(): disabled env → library load → init. `quiet` mirrors
    /// the retry loop: no extra logging, same return value.
    pub fn initialize(&self) -> bool {
        if self.is_initialized() {
            return true;
        }
        if std::env::var("STEAM_ENABLED").map(|v| v == "false").unwrap_or(false) {
            self.record_failure("disabled", "Steam integration disabled via STEAM_ENABLED=false".into());
            return false;
        }
        // One init at a time; a concurrent caller answers "not initialized
        // yet" right away and retries later instead of blocking on this one.
        if self.init_in_progress.swap(true, Ordering::SeqCst) {
            return self.is_initialized();
        }
        struct InitGuard<'a>(&'a AtomicBool);
        impl Drop for InitGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let _init_guard = InitGuard(&self.init_in_progress);
        *self.attempts.lock().unwrap_or_else(|e| e.into_inner()) += 1;

        #[cfg(debug_assertions)]
        if let Some(fake) = crate::e2e::fake_steam() {
            if !fake.steam_up() {
                self.record_failure("steam-api", "Steam is not running (e2e fake)".into());
                return false;
            }
            let (rtx, rrx) = std::sync::mpsc::channel();
            let sent = self
                .steam_thread()
                .map(|tx| tx.send(SteamMsg::InitFake { fake, reply: rtx }).is_ok())
                .unwrap_or(false);
            if sent && rrx.recv_timeout(Duration::from_secs(5)).is_ok() {
                self.initialized.store(true, std::sync::atomic::Ordering::SeqCst);
                *self.last_failure.lock().unwrap_or_else(|e| e.into_inner()) = None;
                return true;
            }
            return false;
        }

        // Resolve the library once; a missing file is a 'native-module' failure.
        let lib_path = {
            let cached = self.lib_path.lock().unwrap_or_else(|e| e.into_inner()).clone();
            match cached {
                Some(p) if p.exists() => Some(p),
                _ => library_candidates(&self.data_dir, self.resource_dir.as_deref())
                    .into_iter()
                    .find(|p| p.exists())
                    .inspect(|p| {
                        *self.lib_path.lock().unwrap_or_else(|e| e.into_inner()) = Some(p.clone());
                    }),
            }
        };
        let Some(lib_path) = lib_path else {
            self.record_failure("native-module", "no steam_api library found".into());
            return false;
        };

        let tx = self.steam_thread();
        let (rtx, rrx) = std::sync::mpsc::channel();
        let msg = SteamMsg::Init { lib_path: lib_path.clone(), reply: rtx };
        let result = match tx {
            Some(tx) if tx.send(msg).is_ok() => rrx
                .recv_timeout(INIT_REPLY_TIMEOUT)
                .map_err(|e| format!("steam thread init reply: {e}"))
                .and_then(|r| r),
            _ => Err("steam thread unavailable".to_string()),
        };
        match result {
            Ok(()) => {
                self.initialized.store(true, std::sync::atomic::Ordering::SeqCst);
                *self.last_failure.lock().unwrap_or_else(|e| e.into_inner()) = None;
                true
            }
            Err(e) => {
                self.record_failure("steam-api", e);
                false
            }
        }
    }

    /// Spawn (once) and return the dedicated Steam thread's channel.
    fn steam_thread(&self) -> Option<std::sync::mpsc::Sender<SteamMsg>> {
        let mut guard = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = guard.as_ref() {
            return Some(tx.clone());
        }
        let (tx, rx) = std::sync::mpsc::channel::<SteamMsg>();
        let data_dir = self.data_dir.clone();
        let initialized = std::sync::Arc::clone(&self.initialized);
        std::thread::Builder::new()
            .name("steam".into())
            .spawn(move || steam_thread_main(rx, data_dir, initialized))
            .ok()?;
        *guard = Some(tx.clone());
        Some(tx)
    }

    /// ensureSteamInitialized() — retry with a cooldown like the original.
    pub fn ensure_initialized(&self) -> bool {
        if self.is_initialized() {
            return true;
        }
        {
            // Only the cooldown check runs under the lock — holding it across
            // initialize() blocked every caller for as long as the init took.
            let mut last = self.last_init_attempt.lock().unwrap_or_else(|e| e.into_inner());
            let now = now_ms();
            if now.saturating_sub(*last) < INIT_RETRY_COOLDOWN_MS {
                return false;
            }
            *last = now;
        }
        self.initialize()
    }

    pub fn avatar_url(&self) -> Option<String> {
        self.avatar_url.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Background avatar fetch — Electron grabs `<avatarMedium>` from the
    /// public steamcommunity XML profile once per session.
    pub fn ensure_avatar_fetch(&self, steam_id: u64) {
        if self
            .avatar_fetch_started
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let slot = std::sync::Arc::clone(&self.avatar_url);
        std::thread::spawn(move || {
            let url = format!("https://steamcommunity.com/profiles/{steam_id}?xml=1");
            let out = std::process::Command::new("curl").no_window()
                .args(["-fsSL", "--max-time", "15", &url])
                .output();
            let Ok(out) = out else { return };
            if !out.status.success() {
                return;
            }
            let xml = String::from_utf8_lossy(&out.stdout);
            let found = xml
                .split("<avatarMedium><![CDATA[")
                .nth(1)
                .and_then(|r| r.split("]]>").next())
                .map(str::to_string);
            if let Some(u) = found {
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(u);
            }
        });
    }

    /// Run `f` on the dedicated Steam thread, or None when not initialized.
    /// Never call this from inside a Steam job — the reply would deadlock.
    pub fn with_client<R>(&self, f: impl FnOnce(&SteamClient) -> R + Send) -> Option<R>
    where
        R: Send,
    {
        if !self.is_initialized() {
            return None;
        }
        let tx = self.tx.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
        let (rtx, rrx) = std::sync::mpsc::channel();
        // Who owns `f`: the job claims it to run it, a timed-out caller claims
        // it to abandon it. Exactly one side wins.
        let claim = Arc::new(AtomicU8::new(JOB_PENDING));
        let job_claim = Arc::clone(&claim);
        // Never dropped by the job: an abandoned `f` may borrow from a frame
        // that has already returned, so it is leaked instead.
        let f = std::mem::ManuallyDrop::new(f);
        let job = Box::new(move |c: &SteamClient| {
            if job_claim
                .compare_exchange(JOB_PENDING, JOB_RUNNING, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                let f = std::mem::ManuallyDrop::into_inner(f);
                let _ = rtx.send(f(c));
            }
        });
        // SAFETY: scoped-channel pattern — `f` only runs once the job wins
        // the claim, and from then on the caller waits for the reply without
        // a deadline, so `f`'s borrowed captures can never outlive this frame.
        // A caller that times out first wins the claim instead and the job
        // never touches `f` (nor drops it: ManuallyDrop). If the steam thread
        // is gone the send below fails first.
        let job: Box<dyn FnOnce(&SteamClient) + Send> = unsafe {
            std::mem::transmute::<
                Box<dyn FnOnce(&SteamClient) + Send + '_>,
                Box<dyn FnOnce(&SteamClient) + Send + 'static>,
            >(job)
        };
        if tx.send(SteamMsg::Job(job)).is_err() {
            return None;
        }
        match rrx.recv_timeout(JOB_REPLY_TIMEOUT) {
            Ok(r) => Some(r),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => None,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if claim
                    .compare_exchange(JOB_PENDING, JOB_ABANDONED, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    eprintln!(
                        "steam: job still queued after {}s (Steam thread busy or stuck); gave up",
                        JOB_REPLY_TIMEOUT.as_secs()
                    );
                    return None;
                }
                // Already running with our borrows: returning now would be a
                // use-after-free, so wait it out — every job's own Steam waits
                // are bounded.
                eprintln!(
                    "steam: job still running after {}s; waiting for it to finish",
                    JOB_REPLY_TIMEOUT.as_secs()
                );
                rrx.recv().ok()
            }
        }
    }

    /// SteamAPI_Shutdown on the Steam thread, waiting briefly for it — called
    /// on app exit so Steam drops the "playing" state and the pipe cleanly.
    pub fn shutdown(&self) {
        if let Some(tx) = self.tx.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let (dtx, drx) = std::sync::mpsc::channel();
            if tx.send(SteamMsg::Shutdown(dtx)).is_ok() {
                let _ = drx.recv_timeout(Duration::from_secs(2));
            }
            self.initialized.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

/// How often the Steam thread probes `SteamAPI_IsSteamRunning` while it holds
/// a live client. Steam exiting mid-session (crash, restart, an update) used
/// to leave `initialized` true forever: every call burned its full timeout
/// against a dead pipe, and nothing ever found its way back to `initialize()`.
/// Two seconds bounds the blind window without polling the API on every tick.
const STEAM_LIVENESS_EVERY: Duration = Duration::from_secs(2);

/// The dedicated Steam thread: owns the client, services jobs, pumps
/// `SteamAPI_RunCallbacks` every iteration (~15 ms worst-case tick).
/// Long waits inside a job pump via `wait_call_result` on this same thread,
/// so the pipe is always drained by the thread that owns it.
///
/// `initialized` is this thread's to clear: on noticing Steam itself has gone
/// away it shuts the client down and flips the flag, so the service reports
/// "not initialized" again and the next `ensure_initialized` call — the join
/// flow's start, the Steam banner's retry — re-runs `initialize()` against the
/// Steam that (may) have come back, instead of queuing onto a dead pipe.
fn steam_thread_main(
    rx: std::sync::mpsc::Receiver<SteamMsg>,
    data_dir: PathBuf,
    initialized: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let mut client: Option<SteamClient> = None;
    let mut last_liveness = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(15)) {
            Ok(SteamMsg::Init { lib_path, reply }) => {
                if client.is_some() {
                    let _ = reply.send(Ok(()));
                } else {
                    let _ = reply.send(NativeClient::init(&lib_path, &data_dir).map(|c| {
                        client = Some(SteamClient::Native(c));
                    }));
                }
            }
            #[cfg(debug_assertions)]
            Ok(SteamMsg::InitFake { fake, reply }) => {
                client = Some(SteamClient::Fake(fake));
                let _ = reply.send(Ok(()));
            }
            Ok(SteamMsg::Job(job)) => {
                if let Some(c) = &client {
                    // A panicking job must not take the Steam thread with it:
                    // `initialized` would stay true while every later call
                    // returned None. The caller sees its reply channel drop.
                    let run = std::panic::AssertUnwindSafe(|| job(c));
                    if std::panic::catch_unwind(run).is_err() {
                        eprintln!("steam: a job panicked; the Steam thread keeps running");
                    }
                }
            }
            Ok(SteamMsg::Shutdown(done)) => {
                if let Some(c) = client.take() {
                    c.shutdown();
                }
                let _ = done.send(());
                break;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if let Some(c) = &client {
            c.run_callbacks();
        }
        // Steam-death check: throttled, Native clients only (the e2e fake
        // decides its own steam_up). A job dispatched just before Steam dies
        // still runs out its own bounded waits; this catches the state before
        // the *next* one does.
        let steam_dead = match &client {
            Some(SteamClient::Native(nc)) if last_liveness.elapsed() >= STEAM_LIVENESS_EVERY => {
                last_liveness = Instant::now();
                !nc.is_steam_running()
            }
            _ => false,
        };
        if steam_dead {
            // Only reachable when the match above saw a Native client, and
            // this thread is `client`'s only mutator, so the take is a Native.
            if let Some(SteamClient::Native(nc)) = client.take() {
                nc.shutdown();
                initialized.store(false, Ordering::SeqCst);
                eprintln!(
                    "steam: Steam exited mid-session; client torn down, \
                     it re-initializes when Steam comes back"
                );
            }
        }
    }
}

impl NativeClient {
    fn shutdown(&self) {
        unsafe { (self.api.shutdown)() }
    }

    pub fn is_steam_running(&self) -> bool {
        unsafe { (self.api.is_steam_running)() }
    }
}

// ---------------------------------------------------------------------------
// The client every job sees: libsteam_api, or the e2e harness's fake
// ---------------------------------------------------------------------------

/// What `with_client` hands a job. The fake exists only in debug builds and
/// only under DZBL_E2E=1 (see e2e.rs); release builds have the one variant.
pub enum SteamClient {
    Native(NativeClient),
    #[cfg(debug_assertions)]
    Fake(std::sync::Arc<crate::e2e::FakeSteam>),
}

macro_rules! delegate {
    ($( fn $name:ident(&self $(, $arg:ident : $ty:ty)*) -> $ret:ty; )*) => {
        $(
            pub fn $name(&self $(, $arg: $ty)*) -> $ret {
                match self {
                    SteamClient::Native(c) => c.$name($($arg),*),
                    #[cfg(debug_assertions)]
                    SteamClient::Fake(f) => f.$name($($arg),*),
                }
            }
        )*
    };
}

impl SteamClient {
    delegate! {
        fn steam_id(&self) -> u64;
        fn persona_name(&self) -> Option<String>;
        fn level(&self) -> i32;
        fn friends_in_game(&self) -> Vec<FriendInGame>;
        fn friend_avatar(&self, id: u64) -> Option<FriendAvatar>;
        fn subscribed_items(&self) -> Result<Vec<u64>, String>;
        fn item_state(&self, id: u64) -> u32;
        fn install_info(&self, id: u64) -> Option<(u64, String, u32)>;
        fn download_info(&self, id: u64) -> Option<(u64, u64)>;
        fn download(&self, id: u64, high_priority: bool) -> bool;
        fn subscribe(&self, id: u64, timeout: Duration) -> Result<bool, String>;
        fn unsubscribe(&self, id: u64, timeout: Duration) -> Result<bool, String>;
        fn get_items(&self, ids: &[u64], timeout: Duration) -> Result<Vec<Option<Value>>, String>;
        fn get_item(&self, id: u64, timeout: Duration) -> Result<Option<Value>, String>;
        fn is_steam_running(&self) -> bool;
    }

    /// `subscribe` that stops waiting once `cancel` is set. The e2e fake has
    /// no wait to cut short, so it subscribes as usual.
    pub fn subscribe_cancellable(
        &self,
        id: u64,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<bool, String> {
        match self {
            SteamClient::Native(c) => c.subscribe_cancellable(id, timeout, Some(cancel)),
            #[cfg(debug_assertions)]
            SteamClient::Fake(f) => f.subscribe(id, timeout),
        }
    }

    fn run_callbacks(&self) {
        match self {
            SteamClient::Native(c) => c.run_callbacks(),
            #[cfg(debug_assertions)]
            SteamClient::Fake(_) => {}
        }
    }

    fn shutdown(&self) {
        match self {
            SteamClient::Native(c) => c.shutdown(),
            #[cfg(debug_assertions)]
            SteamClient::Fake(_) => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Shared shape helpers for the IPC layer
// ---------------------------------------------------------------------------

/// `getItemDownloadInfo`'s shape.
pub fn download_info_json(service: &SteamService, id: u64) -> Value {
    match service.with_client(|c| {
        let state = c.item_state(id);
        let dl = c.download_info(id);
        (state, dl)
    }) {
        None => json!({ "success": false, "error": "Steam not initialized" }),
        Some((state, dl)) => {
            let is_downloading = state & item_state::DOWNLOADING != 0;
            let pending = state & item_state::DOWNLOAD_PENDING != 0;
            let installed = state & item_state::INSTALLED != 0;
            let (down, total) = dl.unwrap_or((0, 0));
            json!({
                "success": true,
                "bytesDownloaded": down,
                "bytesTotal": total,
                "active": total > 0 || is_downloading,
                "itemState": state,
                "isInstalled": installed,
                "isDownloading": is_downloading,
                "isDownloadPending": pending,
            })
        }
    }
}

#[cfg(test)]
mod file_size_tests {
    use super::file_size_from_raw;

    #[test]
    fn sizes_past_2_gib_are_not_sign_extended() {
        assert_eq!(file_size_from_raw(1234), 1234);
        assert_eq!(file_size_from_raw(-1), u32::MAX as u64);
        // 3 GiB as Steam stores it in the int32 field
        assert_eq!(file_size_from_raw(3_221_225_472u32 as i32), 3_221_225_472);
    }
}

#[cfg(test)]
mod friend_game_tests {
    use super::*;

    fn info(game_id: u64, ip: u32, port: u16, query_port: u16) -> [u8; FRIEND_GAME_INFO_SIZE] {
        let mut buf = [0u8; FRIEND_GAME_INFO_SIZE];
        buf[0..8].copy_from_slice(&game_id.to_ne_bytes());
        buf[8..12].copy_from_slice(&ip.to_ne_bytes());
        buf[12..14].copy_from_slice(&port.to_ne_bytes());
        buf[14..16].copy_from_slice(&query_port.to_ne_bytes());
        buf
    }

    #[test]
    fn reads_the_server_a_friend_is_on() {
        let ip = u32::from(std::net::Ipv4Addr::new(51, 38, 12, 7));
        assert_eq!(
            NativeClient::read_dayz_game(&info(221100, ip, 2302, 27016)),
            Some((Some("51.38.12.7".to_string()), 2302, 27016))
        );
    }

    #[test]
    fn a_friend_in_the_menus_has_no_server() {
        assert_eq!(NativeClient::read_dayz_game(&info(221100, 0, 0, 0)), Some((None, 0, 0)));
    }

    #[test]
    fn a_friend_in_another_game_is_skipped() {
        assert_eq!(NativeClient::read_dayz_game(&info(730, 0x0A00_0001, 27015, 27015)), None);
    }
}
