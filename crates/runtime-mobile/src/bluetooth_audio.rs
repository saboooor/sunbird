//! Filters AndroidAudioRouter's (action, argument) pairs before Java applies them.
use std::{
   ffi::c_void,
   ptr,
   sync::{
      Mutex, OnceLock, PoisonError,
      atomic::{AtomicBool, Ordering},
   },
};

use jni_sys::{
   JNIEnv, JNINativeMethod, JNI_OK, jboolean, jclass, jint, jintArray, jlong, jobjectArray, jstring,
};
use phoenix_runtime::UiRefusal;

use crate::jvm::{app_class, clear_exception, env, jni, nul_terminated, static_method};

static ON: AtomicBool = AtomicBool::new(false);
static HOLDS: Mutex<Vec<u64>> = Mutex::new(Vec::new());
static INSTALLED: OnceLock<()> = OnceLock::new();

pub fn take() -> Result<u64, UiRefusal> {
   let mut holds = HOLDS.lock().unwrap_or_else(PoisonError::into_inner);
   if INSTALLED.get().is_none() {
      // The action numbers are private to Discord's Java router.
      let info = crate::discord_update::installed().map_err(|_| UiRefusal::Failed)?;
      if !matches!(info.version_code, 356207 | 358202) {
         return Err(UiRefusal::NotFoundInThisBuild);
      }
      let env = env().ok_or(UiRefusal::Failed)?;
      // SAFETY: this thread owns env and all temporary references stay in the frame.
      unsafe {
         if jni!(env, PushLocalFrame, 16) != JNI_OK {
            clear_exception(env);
            return Err(UiRefusal::Failed);
         }
         let result = bind(env);
         clear_exception(env);
         jni!(env, PopLocalFrame, ptr::null_mut());
         result?;
      }
      let _ = INSTALLED.set(());
   }
   let handle = crate::bridge::next_handle();
   holds.push(handle);
   ON.store(true, Ordering::Release);
   Ok(handle)
}

pub fn release(handle: u64) -> bool {
   let mut holds = HOLDS.lock().unwrap_or_else(PoisonError::into_inner);
   let Some(at) = holds.iter().position(|id| *id == handle) else { return false };
   holds.swap_remove(at);
   ON.store(!holds.is_empty(), Ordering::Release);
   true
}

fn compact(actions: &mut [jint]) -> usize {
   const SET_MODE: jint = 3;
   const MODE_IN_COMMUNICATION: jint = 3;
   let mut kept = 0;
   for at in (0..actions.len()).step_by(2) {
      if actions[at..at + 2] != [SET_MODE, MODE_IN_COMMUNICATION] {
         actions.copy_within(at..at + 2, kept);
         kept += 2;
      }
   }
   kept
}

unsafe fn filtered(env: *mut JNIEnv, array: jintArray, count: jint) -> jint {
   // Both supported routers allocate 32 ints and pass counts in ints, not pairs.
   let mut actions = [0; 32];
   let Ok(n) = usize::try_from(count) else { return count };
   if !ON.load(Ordering::Acquire) || n == 0 || n > actions.len() || !n.is_multiple_of(2) || array.is_null() {
      return count;
   }
   // SAFETY: array is the router's output int[] and both copies fit the local buffer.
   unsafe {
      if jni!(env, ExceptionCheck) || jni!(env, GetArrayLength, array) < count {
         return count;
      }
      jni!(env, GetIntArrayRegion, array, 0, count, actions.as_mut_ptr());
      if clear_exception(env) { return count }
      let kept = compact(&mut actions[..n]);
      if kept == n { return count }
      let kept = jint::try_from(kept).unwrap_or(count);
      if kept > 0 {
         jni!(env, SetIntArrayRegion, array, 0, kept, actions.as_ptr());
         if clear_exception(env) { return count }
      }
      kept
   }
}

// Each action producer takes a handle, a timestamp, event arguments and the output array.
macro_rules! routes {
   ($( $name:ident ($($arg:ident : $ty:ty),*) $sig:literal; )+) => {
      $(
         #[allow(non_snake_case, reason = "matches Discord's exported JNI name")]
         mod $name {
            use super::*;
            pub(super) type Original = unsafe extern "system" fn(*mut JNIEnv, jclass, jlong, jlong, $($ty,)* jintArray) -> jint;
            pub(super) static ORIGINAL: OnceLock<Original> = OnceLock::new();

            pub(super) unsafe extern "system" fn wrapped(
               env: *mut JNIEnv, class: jclass, handle: jlong, now: jlong, $($arg: $ty,)* out: jintArray,
            ) -> jint {
               let Some(original) = ORIGINAL.get() else { return 0 };
               // SAFETY: bind checks this descriptor before publishing the wrapper.
               unsafe { filtered(env, out, original(env, class, handle, now, $($arg,)* out)) }
            }
         }
      )+

      unsafe fn bind(env: *mut JNIEnv) -> Result<(), UiRefusal> {
         // SAFETY: the caller provides a JNI local frame. The symbols come from Discord's
         // already loaded host. Their JNI signatures are checked before registration.
         unsafe {
            let class = app_class(env, "com.discord.media.audio.route.NativeAudioRoute")
               .map_err(|_| UiRefusal::NotFoundInThisBuild)?;
            let host = libc::dlopen(c"liblibdiscord_wasm_host.so".as_ptr(), libc::RTLD_NOW | libc::RTLD_NOLOAD);
            if host.is_null() { return Err(UiRefusal::NotFoundInThisBuild) }
            let result = (|| {
               let mut methods = Vec::new();
               $(
                  let name = nul_terminated(concat!(stringify!($name), "\0"));
                  let descriptor = nul_terminated(concat!($sig, "\0"));
                  static_method(env, class, name, descriptor).map_err(|_| UiRefusal::NotFoundInThisBuild)?;
                  let export = nul_terminated(concat!("Java_com_discord_media_audio_route_NativeAudioRoute_", stringify!($name), "\0"));
                  let addr = libc::dlsym(host, export.as_ptr());
                  if addr.is_null() { return Err(UiRefusal::NotFoundInThisBuild) }
                  let _ = $name::ORIGINAL.set(std::mem::transmute::<*mut c_void, $name::Original>(addr));
                  methods.push(JNINativeMethod {
                     name: name.as_ptr().cast_mut(), signature: descriptor.as_ptr().cast_mut(),
                     fnPtr: $name::wrapped as *mut c_void,
                  });
               )+
               let count = jint::try_from(methods.len()).map_err(|_| UiRefusal::Failed)?;
               if jni!(env, RegisterNatives, class, methods.as_ptr(), count) != JNI_OK {
                  return Err(UiRefusal::Failed);
               }
               Ok(())
            })();
            // Discord owns the library as long as these native methods are live.
            libc::dlclose(host);
            result
         }
      }
   };
}

routes! {
   nativeActiveHeadsetChanged(name: jstring) "(JJLjava/lang/String;[I)I";
   nativeApplyFailed(action: jint) "(JJI[I)I";
   nativeCommunicationDeviceChanged(device: jint) "(JJI[I)I";
   nativeDevicesChanged(ids: jintArray, types: jintArray, names: jobjectArray, addresses: jobjectArray, extra: jintArray) "(JJ[I[I[Ljava/lang/String;[Ljava/lang/String;[I[I)I";
   nativeFocusLost(transient: jboolean) "(JJZ[I)I";
   nativeFocusRegained() "(JJ[I)I";
   nativeModeEnteredCommunication() "(JJ[I)I";
   nativeRunPosted(action: jint, first: jboolean, second: jboolean, third: jboolean, name: jstring) "(JJIZZZLjava/lang/String;[I)I";
   nativeScoStateChanged(state: jint, active: jboolean) "(JJIZ[I)I";
   nativeSetBluetoothPermission(granted: jboolean) "(JJZ[I)I";
   nativeSetContext(first: jboolean, second: jboolean, third: jboolean) "(JJZZZ[I)I";
   nativeSetPreferred(name: jstring) "(JJLjava/lang/String;[I)I";
   nativeSetSpeaker(on: jboolean) "(JJZ[I)I";
   nativeSetStreamOrActivity(active: jboolean) "(JJZ[I)I";
   nativeSetTelecom(on: jboolean) "(JJZ[I)I";
   nativeTimer() "(JJ[I)I";
}

#[cfg(test)]
mod tests {
   use super::compact;

   #[test]
   fn removes_only_enter_communication() {
      let mut actions = [3, 3, 7, 3, 3, 0, 3, 3, 4, 9];
      let len = compact(&mut actions);
      assert_eq!(&actions[..len], &[7, 3, 3, 0, 4, 9]);
      assert_eq!(compact(&mut [3, 3]), 0);
      assert_eq!(compact(&mut []), 0);
   }
}
