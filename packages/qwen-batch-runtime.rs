//! Opt-in native BF16 Qwen renderer; each job retains the existing signed lease/upload path.
use serde_json::{json,Value};
use std::{fs,path::Path,process::{Command,Stdio}};
use sha2::{Digest,Sha256};
pub const ID:&str="qwen-image-bf16-batched-832x480-v1";
pub const RUNNER:&str=include_str!("../workers/media/qwen_batch.py");
pub fn selected(home:&Path)->bool{cfg!(target_os="linux")&&std::env::var("OPENGPU_MEDIA_QWEN_BATCH").as_deref()==Ok("1")&&home.join("media/qwen-batch/config.json").is_file()}
pub fn qualified(home:&Path,cap:u8)->bool{
 let read=|name:&str|fs::read(home.join(format!("media/qwen-batch/{name}.json"))).ok().and_then(|b|serde_json::from_slice::<Value>(&b).ok());
 let Some(v)=read("verified")else{return false};
 v["ready"]==true&&v["profile_id"]==ID&&v["cap_percent"]==cap
 &&v["runner_sha256"]==hex::encode(Sha256::digest(RUNNER.replace("\r\n","\n").as_bytes()))
 &&v["max_batch"]==5&&super::media_runtime::memory::MediaBudget::detect(cap).contribution_budget_bytes.unwrap_or(0)>=80*1024*1024*1024
}
pub fn ready(home:&Path,cap:u8)->bool{
 if !qualified(home,cap){return false}
 let Some(v)=fs::read(home.join("media/qwen-batch/active.json")).ok().and_then(|b|serde_json::from_slice::<Value>(&b).ok()) else{return false};
 v["ready"]==true&&v["pid"].as_u64().and_then(|p|super::media_runtime::drain::process_stamp(p as u32)).is_some_and(|s|v["start_ticks"]==s)
}
pub fn prepare(home:&Path)->Result<std::path::PathBuf,String>{
 let path=home.join("media/qwen-batch/runner.py");fs::create_dir_all(path.parent().unwrap()).map_err(|e|e.to_string())?;
 fs::write(&path,RUNNER.replace("\r\n","\n")).map_err(|e|e.to_string())?;Ok(path)
}
pub fn generate(home:&Path,root:&Path,endpoint:&str,cap:u8,extra:&[String])->Result<(),String>{
 if !ready(home,cap){return Err("Qwen batching renderer is not qualified and ready".into())}
 let value=|key:&str|extra.iter().position(|s|s==key).and_then(|i|extra.get(i+1)).cloned().ok_or_else(||format!("Missing {key}"));
 let status=Command::new("python3").arg("-u").arg(prepare(home)?).arg("generate")
 .arg("--home").arg(home).arg("--root").arg(root).arg("--endpoint").arg(endpoint)
 .arg("--cap").arg(cap.to_string()).arg("--prompt").arg(value("--prompt")?)
 .arg("--seed").arg(value("--seed")?).stdin(Stdio::null()).status().map_err(|e|e.to_string())?;
 if status.success(){Ok(())}else{Err("Native Qwen image generation failed".into())}
}
pub fn validate_job(job:&Value)->Result<(),String>{
 let q=&job["quote"];
 if job["profile_id"]!=ID||q["operation"]!="text_to_image"||q["model"]!="Qwen/Qwen-Image"
 ||q["steps"]!=30||q["width"]!=832||q["height"]!=480{return Err("Native Qwen job profile mismatch".into())}Ok(())
}
#[cfg(test)] mod tests{use super::*;#[test]fn rejects_mixed_profile_or_shape(){let mut j=json!({"profile_id":ID,"quote":{"operation":"text_to_image","model":"Qwen/Qwen-Image","steps":30,"width":832,"height":480}});assert!(validate_job(&j).is_ok());j["quote"]["width"]=1024.into();assert!(validate_job(&j).is_err());}}
