//! Contributor media bytes are transient. Metadata and model weights are not swept.
use std::{fs,path::{Path,PathBuf}};
fn owned_name(name:&str,comfy:bool,reference_only:bool)->bool {
 let Some((stem,extension))=name.rsplit_once('.') else{return false};
 if !["png","mp4","json"].contains(&extension){return false}
 if reference_only{return stem.strip_prefix("reference-").is_some_and(|s|uuid::Uuid::parse_str(s).is_ok())&&extension=="png"}
 if comfy {return stem.get(..32).is_some_and(|s|uuid::Uuid::parse_str(s).is_ok())&&stem.get(32..).is_some_and(|s|s.starts_with('_')&&s.chars().all(|c|c=='_'||c.is_ascii_digit()))}
 // An interrupted MP4 validation/write may leave this exact worker-generated suffix.
 let parts:Vec<_>=stem.split('.').collect();if extension=="mp4"&&parts.len()==4&&parts[1]=="mp4"&&parts[3]=="partial"&&uuid::Uuid::parse_str(parts[0]).is_ok()&&uuid::Uuid::parse_str(parts[2]).is_ok(){return true}
 let stem=["mflux-","ltx-","dreamshaper-","opengpu-input-"].iter().find_map(|p|stem.strip_prefix(p)).unwrap_or(stem);
 uuid::Uuid::parse_str(stem).is_ok()
}
pub fn sweep(home:&Path)->Result<usize,String>{
 // A pending completion may be recovering an upload; let its durable path finish first.
 let pending=home.join("media/pending-completion.json");let mut protected=Vec::new();
 if pending.exists(){
  let bytes=fs::read(&pending).map_err(|e|e.to_string())?;if bytes.len()>65536{return Err("Pending completion metadata too large".into())}
  let v:serde_json::Value=serde_json::from_slice(&bytes).map_err(|_|"Invalid pending completion metadata")?;
  if !v["_local_cleanup"]["artifact_name"].is_string(){return Ok(0)}
  for key in ["artifact_name","comfy_output_filename"]{if let Some(name)=v["_local_cleanup"][key].as_str(){protected.push(name.to_owned())}}
 }
 let Ok(root)=home.canonicalize() else{return Ok(0)};
 let dirs=[("media/artifacts",false,false),("media/inputs",false,false),("media/outputs/opengpu",true,false),("media",false,true),
 ("image-models/z-image-turbo-4bit/generated",false,false),("image-models/flux2-klein-4b-4bit/generated",false,false),
 ("image-models/flux2-klein-4b-8bit/generated",false,false),("video-models/ltx-2.3-q4/generated",false,false)];
 let mut count=0;
 for (dir,comfy,reference) in dirs {
  let parent=home.join(dir);if !parent.exists(){continue}
  if fs::symlink_metadata(&parent).map_err(|e|e.to_string())?.file_type().is_symlink(){continue}
  let resolved=parent.canonicalize().map_err(|e|e.to_string())?;if !resolved.starts_with(&root){return Err("Media scratch directory escaped contributor home".into())}
  for entry in fs::read_dir(&parent).map_err(|e|e.to_string())? {
   let entry=entry.map_err(|e|e.to_string())?;let name=entry.file_name();let Some(name)=name.to_str() else{continue};
   if protected.iter().any(|n|n==name)||!owned_name(name,comfy,reference)||!entry.file_type().map_err(|e|e.to_string())?.is_file(){continue}
   match fs::remove_file(entry.path()){Ok(())=>count+=1,Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{},Err(e)=>return Err(e.to_string())}
  }
 }
 // Native Comfy owns these UUID directories; remove temporary previews/frames after it exits.
 let media=home.join("media");if media.exists()&&!fs::symlink_metadata(&media).map_err(|e|e.to_string())?.file_type().is_symlink()&&media.canonicalize().map_err(|e|e.to_string())?.starts_with(&root){for entry in fs::read_dir(&media).map_err(|e|e.to_string())? {
  let entry=entry.map_err(|e|e.to_string())?;let name=entry.file_name();let Some(name)=name.to_str() else{continue};
  if name.strip_prefix("native-temp-").is_some_and(|id|uuid::Uuid::parse_str(id).is_ok())&&entry.file_type().map_err(|e|e.to_string())?.is_dir() {
   let path=entry.path();if path.canonicalize().map_err(|e|e.to_string())?.parent()!=Some(media.canonicalize().map_err(|e|e.to_string())?.as_path()){return Err("Native temporary directory escaped media root".into())}fs::remove_dir_all(path).map_err(|e|e.to_string())?;count+=1;
  }
 }}
 // This private directory contains renderer previews and temporary frames only.
 let temporary=home.join("media/comfy-temp");if temporary.exists()&&!fs::symlink_metadata(&temporary).map_err(|e|e.to_string())?.file_type().is_symlink(){
  if !temporary.canonicalize().map_err(|e|e.to_string())?.starts_with(&root){return Err("Renderer temporary directory escaped contributor home".into())}
  for e in fs::read_dir(&temporary).map_err(|e|e.to_string())?{let e=e.map_err(|e|e.to_string())?;let kind=e.file_type().map_err(|e|e.to_string())?;if kind.is_file(){fs::remove_file(e.path()).map_err(|e|e.to_string())?;count+=1}else if kind.is_dir(){fs::remove_dir_all(e.path()).map_err(|e|e.to_string())?;count+=1}}
 }
 Ok(count)
}
pub struct Guard(PathBuf);
impl Guard{pub fn new(home:&Path)->Self{Self(home.to_path_buf())}}
impl Drop for Guard{fn drop(&mut self){if let Err(e)=sweep(&self.0){eprintln!("Media scratch cleanup: {e}")}}}
#[cfg(test)]mod tests {
 use super::*;
 #[test]fn stale_outputs_are_removed_but_pending_uploads_and_models_survive(){
  let h=std::env::temp_dir().join(format!("media-scratch-{}",uuid::Uuid::new_v4()));fs::create_dir_all(h.join("media/artifacts")).unwrap();fs::create_dir_all(h.join("models")).unwrap();
  let a=h.join(format!("media/artifacts/ltx-{}.mp4",uuid::Uuid::new_v4()));fs::write(&a,b"video").unwrap();fs::write(h.join("models/weights.safetensors"),b"weights").unwrap();fs::write(h.join("media/artifacts/keep.png"),b"user file").unwrap();
  fs::write(h.join("media/pending-completion.json"),b"{}").unwrap();assert_eq!(sweep(&h).unwrap(),0);assert!(a.exists());fs::remove_file(h.join("media/pending-completion.json")).unwrap();assert_eq!(sweep(&h).unwrap(),1);assert!(h.join("models/weights.safetensors").exists());assert!(h.join("media/artifacts/keep.png").exists());assert_eq!(sweep(&h).unwrap(),0);fs::remove_dir_all(h).unwrap();
 }
 #[test]fn failed_job_guard_removes_partial_frames_and_reference(){let h=std::env::temp_dir().join(format!("media-scratch-{}",uuid::Uuid::new_v4()));fs::create_dir_all(h.join("media/outputs/opengpu")).unwrap();let video=h.join(format!("media/outputs/opengpu/{}_00001_.mp4",uuid::Uuid::new_v4().simple()));let reference=h.join(format!("media/reference-{}.png",uuid::Uuid::new_v4()));fs::create_dir_all(h.join("media/artifacts")).unwrap();let partial=h.join(format!("media/artifacts/{}.mp4.{}.partial.mp4",uuid::Uuid::new_v4().simple(),uuid::Uuid::new_v4().simple()));fs::write(&partial,b"interrupted stream").unwrap();fs::write(&video,b"partial").unwrap();fs::write(&reference,b"reference").unwrap();{let _guard=Guard::new(&h);}assert!(!video.exists());assert!(!reference.exists());assert!(!partial.exists());fs::remove_dir_all(h).unwrap();}
 #[cfg(unix)]#[test]fn symlink_outputs_cannot_delete_files_outside_home(){use std::os::unix::fs::symlink;let h=std::env::temp_dir().join(format!("media-scratch-{}",uuid::Uuid::new_v4()));fs::create_dir_all(h.join("media/artifacts")).unwrap();let outside=h.with_extension("keep");fs::write(&outside,b"keep").unwrap();symlink(&outside,h.join(format!("media/artifacts/{}.png",uuid::Uuid::new_v4()))).unwrap();assert_eq!(sweep(&h).unwrap(),0);assert!(outside.exists());fs::remove_dir_all(h).unwrap();fs::remove_file(outside).unwrap();}
}

pub fn sweep_verification(home:&Path)->Result<usize,String>{
 use sha2::{Digest,Sha256};let mut count=0;
 for (root,name) in [("image-models/z-image-turbo-4bit","test.png"),("image-models/flux2-klein-4b-4bit","test.png"),("image-models/flux2-klein-4b-8bit","test.png"),("video-models/ltx-2.3-q4","test.mp4")] {
  let dir=home.join(root);let file=dir.join(name);if !file.exists(){continue}
  let canonical_home=home.canonicalize().map_err(|e|e.to_string())?;if !dir.canonicalize().map_err(|e|e.to_string())?.starts_with(&canonical_home)||!fs::symlink_metadata(&file).map_err(|e|e.to_string())?.is_file(){continue}
  let proof:serde_json::Value=fs::read(dir.join("verified.json")).ok().and_then(|b|serde_json::from_slice(&b).ok()).ok_or("Verification receipt missing; sample preserved")?;
  let bytes=fs::read(&file).map_err(|e|e.to_string())?;if proof["sha256"]!=hex::encode(Sha256::digest(&bytes)){return Err("Verification sample changed; cleanup refused".into())}
  fs::remove_file(file).map_err(|e|e.to_string())?;count+=1;
 }Ok(count)
}
pub fn idle_cleanup(home:&Path)->Result<usize,String>{
 fs::create_dir_all(home.join("media")).map_err(|e|e.to_string())?;let file=fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(home.join("media/worker.lock")).map_err(|e|e.to_string())?;file.try_lock().map_err(|_|"Pause, drain and stop the media worker before manual cleanup")?;Ok(sweep(home)?+sweep_verification(home)?)
}

#[cfg(test)]mod retention_tests {use super::*;
 #[test]fn pending_receipt_protects_its_upload_but_not_reference_or_preview_copies(){
 let h=std::env::temp_dir().join(format!("media-retention-{}",uuid::Uuid::new_v4()));for d in ["media/artifacts","media/inputs","media/comfy-temp/frames"]{fs::create_dir_all(h.join(d)).unwrap()}
 let name=format!("{}.mp4",uuid::Uuid::new_v4());let output=h.join("media/artifacts").join(&name);fs::write(&output,b"pending legacy upload").unwrap();let input=h.join(format!("media/inputs/opengpu-input-{}.png",uuid::Uuid::new_v4()));fs::write(&input,b"reference").unwrap();fs::write(h.join("media/comfy-temp/frames/frame.png"),b"preview").unwrap();fs::write(h.join("media/pending-completion.json"),serde_json::json!({"_local_cleanup":{"artifact_name":name}}).to_string()).unwrap();
 assert_eq!(sweep(&h).unwrap(),2);assert!(output.exists());assert!(!input.exists());assert!(!h.join("media/comfy-temp/frames").exists());fs::remove_dir_all(h).unwrap();
 }
}
