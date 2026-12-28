//! The Android callback only requests a repaint. A late callback can at
//! most wake a newer activity. No raw player or surface pointers cross JNI.
use jni::objects::{GlobalRef, JClass, JValue};
use std::sync::{Arc, Mutex, Weak};

static WINDOW: Mutex<Weak<egui::Context>> = Mutex::new(Weak::new());

extern "system" fn ready(_: jni::JNIEnv, _: JClass) {
    let context = WINDOW.lock().ok().and_then(|weak| weak.upgrade());
    if let Some(ctx) = context { ctx.request_repaint(); }
}

pub fn bind(ctx: &egui::Context, video: &GlobalRef, subs: &GlobalRef) -> Option<Arc<egui::Context>> {
    crate::platform::with_env(|env, activity| {
        let loader = env.call_method(activity, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])?.l()?;
        let name = env.new_string("org.resumo.render.FrameWake")?;
        let class = env.call_method(&loader, "loadClass", "(Ljava/lang/String;)Ljava/lang/Class;", &[JValue::Object(&name)])?.l()?;
        let class = JClass::from(class);
        env.register_native_methods(&class, &[jni::NativeMethod {
            name: "ready".into(), sig: "()V".into(), fn_ptr: ready as *mut std::ffi::c_void,
        }])?;
        env.call_static_method(&class, "watch",
            "(Landroid/graphics/SurfaceTexture;Landroid/graphics/SurfaceTexture;)V",
            &[JValue::Object(video.as_obj()), JValue::Object(subs.as_obj())])?;
        Ok(())
    })?;
    let context = Arc::new(ctx.clone());
    *WINDOW.lock().ok()? = Arc::downgrade(&context);
    Some(context)
}
