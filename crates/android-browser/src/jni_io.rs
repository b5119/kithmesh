//! [`SafIo`] implemented by calling a Kotlin object through JNI (ADR 0018).
//!
//! The Kotlin object (working name `SafIoBridge`) must provide these methods.
//! Every one returns a `String[]` whose first element is a status, so no
//! Kotlin exception has to cross the boundary and the Rust side stays small:
//!
//! | Method | Arguments | Payload after `"ok"` |
//! |---|---|---|
//! | `list` | `(String path)` | 4 strings per entry: name, `"d"` or `"f"`, size, modified unix seconds |
//! | `stat` | `(String path)` | nothing if absent, else the same 4 strings |
//! | `openRead` | `(String path)` | the file descriptor number, from `ParcelFileDescriptor.detachFd()` |
//! | `openWrite` | `(String path)` | the descriptor number; created if missing, truncated if present |
//! | `mkdir`, `delete` | `(String path)` | nothing |
//! | `rename` | `(String old, String new)` | nothing |
//!
//! Status is `"ok"`, `"notfound"`, `"denied"`, `"unsupported"`, or anything
//! else, which is an I/O error whose message is the next element.
//!
//! Nothing here has run against a JVM yet. The signatures are checked by the
//! compiler against the `jni` crate, not by a test.

use std::fs::File;
use std::os::fd::{FromRawFd, RawFd};

use jni::errors::Error as JniError;
use jni::objects::{JObject, JObjectArray, JString};
use jni::refs::Global;
use jni::{jni_sig, jni_str, Env, JValue, JavaVM};
use nexus_agent::saf_backend::{SafError, SafIo};
use nexus_agent::storage::FileEntry;

pub struct JniSafIo {
    vm: JavaVM,
    bridge: Global<JObject<'static>>,
}

impl JniSafIo {
    /// Holds a global reference to `bridge`, so it outlives the calling frame.
    pub fn new(env: &Env, bridge: &JObject) -> Result<Self, JniError> {
        Ok(Self {
            vm: env.get_java_vm()?,
            bridge: env.new_global_ref(bridge)?,
        })
    }

    /// Calls `name` with one or two string arguments and returns the strings
    /// it answered with.
    fn call(&self, name: &str, args: (&str, Option<&str>)) -> Result<Vec<String>, SafError> {
        let io = |e: JniError| SafError::Io(format!("jni: {e}"));
        self.vm
            .attach_current_thread(|env| -> Result<Vec<String>, JniError> {
                let first = env.new_string(args.0)?;
                let reply = match args.1 {
                    None => env.call_method(
                        &self.bridge,
                        name_of(name),
                        jni_sig!("(Ljava/lang/String;)[Ljava/lang/String;"),
                        &[JValue::Object(&first)],
                    )?,
                    Some(second) => {
                        let second = env.new_string(second)?;
                        env.call_method(
                            &self.bridge,
                            name_of(name),
                            jni_sig!("(Ljava/lang/String;Ljava/lang/String;)[Ljava/lang/String;"),
                            &[JValue::Object(&first), JValue::Object(&second)],
                        )?
                    }
                };
                let array = env.cast_local::<JObjectArray<JString>>(reply.l()?)?;
                let len = array.len(env)?;
                let mut out = Vec::with_capacity(len);
                for i in 0..len {
                    let s = array.get_element(env, i)?;
                    out.push(s.try_to_string(env)?);
                }
                Ok(out)
            })
            .map_err(io)
    }

    /// Splits off the status, turning a failure status into a [`SafError`].
    fn payload(&self, name: &str, args: (&str, Option<&str>)) -> Result<Vec<String>, SafError> {
        let mut reply = self.call(name, args)?.into_iter();
        let status = reply
            .next()
            .ok_or_else(|| SafError::Io(format!("{name}: empty reply")))?;
        let rest: Vec<String> = reply.collect();
        match status.as_str() {
            "ok" => Ok(rest),
            // Kotlin sends these as a bare status, so the message is made here.
            "notfound" => Err(SafError::NotFound(format!("{name}: not found"))),
            "denied" => Err(SafError::PermissionDenied(format!(
                "{name}: permission denied (the folder grant may have been revoked)"
            ))),
            "unsupported" => Err(SafError::Unsupported(format!(
                "{name}: not supported by this storage provider"
            ))),
            _ => Err(SafError::Io(format!(
                "{name}: {status} {}",
                rest.first().cloned().unwrap_or_default()
            ))),
        }
    }

    fn fd(&self, name: &str, path: &str) -> Result<File, SafError> {
        let payload = self.payload(name, (path, None))?;
        let fd: RawFd = payload
            .first()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| SafError::Io(format!("{name}: no descriptor in reply")))?;
        // SAFETY: the Kotlin side detached this descriptor and handed over
        // ownership, so nothing else will close it.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn name_of(name: &str) -> &'static jni::strings::JNIStr {
    match name {
        "list" => jni_str!("list"),
        "stat" => jni_str!("stat"),
        "openRead" => jni_str!("openRead"),
        "openWrite" => jni_str!("openWrite"),
        "mkdir" => jni_str!("mkdir"),
        "delete" => jni_str!("delete"),
        _ => jni_str!("rename"),
    }
}

fn entries(payload: &[String]) -> Result<Vec<FileEntry>, SafError> {
    if !payload.len().is_multiple_of(4) {
        return Err(SafError::Io("entry list is not a multiple of 4".into()));
    }
    payload
        .chunks(4)
        .map(|c| {
            Ok(FileEntry {
                name: c[0].clone(),
                is_dir: c[1] == "d",
                size_bytes: c[2].parse().map_err(|_| SafError::Io("bad size".into()))?,
                modified_unix: c[3]
                    .parse()
                    .map_err(|_| SafError::Io("bad modified time".into()))?,
            })
        })
        .collect()
}

impl SafIo for JniSafIo {
    fn list(&self, path: &str) -> Result<Vec<FileEntry>, SafError> {
        entries(&self.payload("list", (path, None))?)
    }

    fn stat(&self, path: &str) -> Result<Option<FileEntry>, SafError> {
        match self.payload("stat", (path, None)) {
            Ok(p) if p.is_empty() => Ok(None),
            Ok(p) => Ok(entries(&p)?.into_iter().next()),
            Err(SafError::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn open_read(&self, path: &str) -> Result<File, SafError> {
        self.fd("openRead", path)
    }

    fn open_write(&self, path: &str) -> Result<File, SafError> {
        self.fd("openWrite", path)
    }

    fn mkdir(&self, path: &str) -> Result<(), SafError> {
        self.payload("mkdir", (path, None)).map(drop)
    }

    fn delete(&self, path: &str) -> Result<(), SafError> {
        self.payload("delete", (path, None)).map(drop)
    }

    fn rename(&self, old: &str, new: &str) -> Result<(), SafError> {
        self.payload("rename", (old, Some(new))).map(drop)
    }
}
