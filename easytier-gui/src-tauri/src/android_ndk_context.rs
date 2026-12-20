//! Install Android application Context into `ndk-context` so hickory-resolver
//! 0.26 can read system DNS without aborting (see `easytier::common::dns`).

use std::sync::OnceLock;

use jni::JNIEnv;
use jni::objects::{GlobalRef, JClass, JObject};
use jni::sys::jobject;

/// Pins the application Context as a process-lifetime JNI global reference;
/// `ndk-context` stores its raw `jobject` and uses it from later DNS lookups.
static ANDROID_CONTEXT_REF: OnceLock<GlobalRef> = OnceLock::new();

fn android_context_global_ref(env: &JNIEnv, context: &JObject) -> Option<jobject> {
    if let Some(existing) = ANDROID_CONTEXT_REF.get() {
        return Some(existing.as_obj().as_raw());
    }
    match env.new_global_ref(context) {
        Ok(global) => {
            // If another thread won the race, `set` returns our extra ref and
            // drops it; the stored one remains valid for the process.
            let _ = ANDROID_CONTEXT_REF.set(global);
            ANDROID_CONTEXT_REF.get().map(|g| g.as_obj().as_raw())
        }
        Err(err) => {
            tracing::error!(
                target: "android_ndk_context",
                ?err,
                "failed to create global ref for Android Context"
            );
            None
        }
    }
}

/// Java: `com.kkrainbow.easytier.MainActivity.initNdkContext(Context)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_kkrainbow_easytier_MainActivity_initNdkContext(
    env: JNIEnv,
    _class: JClass,
    context: JObject,
) {
    let Ok(vm) = env.get_java_vm() else {
        android_log("initNdkContext: get_java_vm failed");
        return;
    };
    if context.as_raw().is_null() {
        android_log("initNdkContext: null Context");
        return;
    }
    let Some(context_ptr) = android_context_global_ref(&env, &context) else {
        android_log("initNdkContext: failed to pin Context as global ref");
        return;
    };
    // SAFETY: `context_ptr` is a process-lifetime JNI global reference kept in
    // `ANDROID_CONTEXT_REF`; `vm` is valid for the process lifetime.
    unsafe {
        easytier::common::dns::install_android_ndk_context(
            vm.get_java_vm_pointer() as *mut std::ffi::c_void,
            context_ptr as *mut std::ffi::c_void,
        );
    }
}

fn android_log(msg: &str) {
    // Avoid depending on android_logger here; logcat via log crate if wired.
    tracing::error!(target: "android_ndk_context", "{msg}");
}
