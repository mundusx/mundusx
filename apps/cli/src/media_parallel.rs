//! Opt-in independent image leases with one shared, loopback-only renderer.
use super::*;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

struct Renderer { child: Child, endpoint: String, output:Option<thread::JoinHandle<()>>, dirty:bool }
impl Renderer {
    fn start(home: &Path) -> Result<Self, String> {
        media_runtime::prepare(home)?;
        let native=crate::qwen_batch::selected(home);
        if native && !crate::qwen_batch::qualified(home,config::load_config().map_err(|e|e.to_string())?.ok_or("Missing config")?.contribution_percent){return Err("Native Qwen renderer is not qualified for this memory cap".into())}
        let script = if native {crate::qwen_batch::prepare(home)?}else{home.join("media/shared_renderer.py")};
        // Exclusive video/edit jobs may retain their managed Comfy model.
        // Release that owned renderer before allocating the BF16 image model.
        if native {
            let cfg=config::load_config().map_err(|e|e.to_string())?.ok_or("Missing config")?;
            media_runtime::run_profile(home,cfg.contribution_percent,None,"stop",false,&[])?;
        }
        if !native {fs::write(&script, include_str!("../../../workers/media/shared_renderer.py")).map_err(|e| e.to_string())?;}
        let mut command=Command::new("python3");command.arg("-u").arg(script);
        if native {let cfg=config::load_config().map_err(|e|e.to_string())?.ok_or("Missing config")?;
            command.arg("serve").arg("--home").arg(home).arg("--parent").arg(std::process::id().to_string()).arg("--cap").arg(cfg.contribution_percent.to_string());
        }else{command.arg(std::process::id().to_string());}
        let mut child = command.env("OPENGPU_HOME", home).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(child.stdout.take().ok_or("Renderer stdout unavailable")?);
        loop {
            let mut line=String::new();
            if reader.read_line(&mut line).map_err(|e|e.to_string())?==0 {break}
            println!("{line}");
            if let Ok(value) = serde_json::from_str::<Value>(&line) {
                if value["event"] == "shared_renderer_ready" {
                    let endpoint = value["endpoint"].as_str().ok_or("Renderer endpoint missing")?.to_string();
                    if !endpoint.starts_with("http://127.0.0.1:") { return Err("Renderer must be loopback-only".into()); }
                    let output=thread::spawn(move||{for line in reader.lines().map_while(Result::ok){println!("{line}");}});
                    return Ok(Self {child,endpoint,output:Some(output),dirty:false});
                }
            }
        }
        let _ = child.wait();
        Err("Shared renderer did not become ready".into())
    }
}
fn clear_idle_cache(endpoint:&str)->Result<(),String>{
    let agent=ureq::AgentBuilder::new().timeout(Duration::from_secs(15)).redirects(0).build();
    let queue:Value=agent.get(&format!("{endpoint}/queue")).call().map_err(|e|e.to_string())?.into_json().map_err(|e|e.to_string())?;
    if queue["queue_running"].as_array().is_none_or(|q|!q.is_empty()) || queue["queue_pending"].as_array().is_none_or(|q|!q.is_empty()){
        return Err("Renderer still has work; cache cleanup deferred".into())
    }
    // This renderer belongs exclusively to the worker. No image leases are
    // active here; retain weights, discard per-request history and tensor cache.
    agent.post(&format!("{endpoint}/history")).send_json(json!({"clear":true})).map_err(|e|e.to_string())?;
    agent.post(&format!("{endpoint}/free")).send_json(json!({"unload_models":false,"free_memory":true})).map_err(|e|e.to_string())?;
    Ok(())
}
impl Drop for Renderer {
    fn drop(&mut self) {
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM); }
        let _ = self.child.wait();
        if let Some(output)=self.output.take(){let _=output.join();}
    }
}

fn image_job(job: &Value) -> bool {
    // Mixing model families can evict weights and break the qualified memory bound.
    job["quote"]["operation"] == "text_to_image"
        && (job["profile_id"] == crate::qwen_batch::ID || job["profile_id"] == serde_json::from_str::<Value>(media_runtime::PROFILE).unwrap()["id"])
}
fn admission_limit(limit:usize,cfg:&Config)->usize {
    cfg.max_jobs.map(|owner|limit.min(owner as usize)).unwrap_or(limit)
}

struct Flight { task: Option<thread::JoinHandle<Result<(),String>>>, root:PathBuf }
impl Drop for Flight {
 fn drop(&mut self){if let Some(task)=self.task.take(){let _=task.join();}}
}

fn reap_workspace(root:&Path,jobs:&Path)->Result<(),String>{
    let valid=root.parent()==Some(jobs) && root.file_name().and_then(|n|n.to_str()).is_some_and(|n|uuid::Uuid::parse_str(n).is_ok());
    let kind=fs::symlink_metadata(root).map_err(|e|e.to_string())?.file_type();
    if !valid || !kind.is_dir() || kind.is_symlink(){return Err("Refusing cleanup outside an owned image workspace".into())}
    if root.join("media/pending-completion.json").exists(){return Err("Recover the pending completion before workspace cleanup".into())}
    fs::remove_dir_all(root).map_err(|e|e.to_string())
}

fn recover(home:&Path, servers:&[String], identity:&DeviceIdentity, node:&str) -> Result<(),String> {
    let pending=home.join("media/pending-completion.json");
    if pending.exists() {
        let body:Value=serde_json::from_slice(&fs::read(&pending).map_err(|e|e.to_string())?).map_err(|e|e.to_string())?;
        let origin=completion_origin(&body,servers)?;
        let mut completion=body.clone();completion.as_object_mut().ok_or("Invalid completion")?.remove("_local_cleanup");
        request(origin,identity,node,"complete",completion)?;
        cleanup_completed_media(home,&body["_local_cleanup"])?;
        fs::remove_file(pending).map_err(|e|e.to_string())?;
    }
    Ok(())
}

fn isolated_execute(server:&str,cfg:&Config,id:&DeviceIdentity,job:&Value,root:&Path,endpoint:&str) -> Result<(),String> {
    fs::create_dir_all(root.join("media")).map_err(|e|e.to_string())?;
    // No credentials are copied into per-job workspaces.
    private_json(&root.join("config.json"),&json!({"paused":true,"connected":false}))?;
    let mut local=cfg.clone();local.contribution.comfyui_url=Some(endpoint.into());
    execute_with(&local,job,root,server,
        |action,video,extra|{
            if action=="generate" && job["profile_id"]==crate::qwen_batch::ID {
                return crate::qwen_batch::generate(&config::config_dir(),root,endpoint,cfg.contribution_percent,extra);
            }
            let mut extra=extra.to_vec();if action=="generate"{extra.push("--shared-renderer".into())}
            media_runtime::run_profile_with_owner(root,cfg.contribution_percent,
                if action=="upload" {None}else{Some(endpoint)},action,video,&extra,None)
        },
        |action,body|request(server,id,&cfg.device_id,action,body))
}

pub(super) fn serve(server:String,limit:usize)->Result<(),String> {
    if !(server.starts_with("https://")||server.starts_with("http://127.0.0.1:")) || server.contains(['@','?','#']) {return Err("Use an HTTPS media-server origin".into())}
    if !(2..=5).contains(&limit){return Err("Image concurrency must be between 2 and 5".into())}
    let home=config::config_dir();fs::create_dir_all(home.join("media/concurrent-jobs")).map_err(|e|e.to_string())?;
    let worker=fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(home.join("media/worker.lock")).map_err(|e|e.to_string())?;
    worker.try_lock().map_err(|_|"A media worker is already running")?;
    let id=identity::load_identity().map_err(|e|e.to_string())?.ok_or("Contributor identity missing")?;
    let servers=configured_servers(&server,std::env::var("OPENGPU_MEDIA_SECONDARY_SERVER_URL").ok().as_deref())?;
    let initial=config::load_config().map_err(|e|e.to_string())?.ok_or("Missing contributor configuration")?;
    if home.join("media/drain-request.json").exists() || initial.paused || !initial.connected {return Ok(())}
    if !warm_eligible(&initial){return Err("Concurrent images require a Linux media-only managed contributor".into())}
    let warm=WarmRuntime::start(&home,initial.contribution_percent)?;
    let mut renderer:Option<Renderer>=if crate::qwen_batch::selected(&home){Some(Renderer::start(&home)?)}else{None};
    let mut flights:Vec<Flight>=Vec::new();
    let mut slot:Option<fs::File>=None;
    let mut cursor=0usize;
    let jobs=home.join("media/concurrent-jobs");
    // Resume durable completion receipts before accepting any new leases.
    for entry in fs::read_dir(&jobs).map_err(|e|e.to_string())? {
        let entry=entry.map_err(|e|e.to_string())?;
        if entry.file_type().map_err(|e|e.to_string())?.is_dir() && uuid::Uuid::parse_str(&entry.file_name().to_string_lossy()).is_ok(){
            recover(&entry.path(),&servers,&id,&initial.device_id)?;
            reap_workspace(&entry.path(),&jobs)?;
        }
    }
    println!("Concurrent media worker: {limit} independent image requests; shared renderer schedules GPU sampling");
    loop {
        let mut index=0;
        while index<flights.len() {
            if !flights[index].task.as_ref().unwrap().is_finished(){index+=1;continue}
            let mut flight=flights.swap_remove(index);
            let result=flight.task.take().unwrap().join().map_err(|_|"Image task panicked")?;
            if let Err(error)=result {eprintln!("Concurrent image request: {error}");}
            recover(&flight.root,&servers,&id,&initial.device_id)?;
            // This exact UUID workspace was created by us and contains no user paths.
            reap_workspace(&flight.root,&jobs)?;
        }
        let cfg=config::load_config().map_err(|e|e.to_string())?.ok_or("Missing configuration")?;
        let drain=home.join("media/drain-request.json").exists() || crate::settings_drain::active(&home);
        let stopping=cfg.paused || !cfg.connected || !media_power_ready(&home)
            || cfg.contribution_percent!=initial.contribution_percent || !warm_eligible(&cfg);
        if flights.is_empty() {
            slot.take();
            if drain || stopping {drop(renderer.take());drop(warm);return Ok(())}
            if let Some(runtime)=renderer.as_mut(){if runtime.dirty {
                match if crate::qwen_batch::selected(&home){Ok(())}else{clear_idle_cache(&runtime.endpoint)}{Ok(())=>runtime.dirty=false,Err(e)=>eprintln!("Media cache cleanup: {e}")}
            }}
            recover(&home,&servers,&id,&cfg.device_id)?;
            crate::media_scratch::sweep(&home)?;
            crate::media_scratch::sweep_verification(&home)?;
        }
        if drain || stopping || flights.len()>=admission_limit(limit,&cfg) {thread::sleep(Duration::from_millis(250));continue}
        let server=servers[cursor%servers.len()].clone();cursor=cursor.wrapping_add(1);
        if renderer.is_none() && crate::qwen_batch::selected(&home) {renderer=Some(Renderer::start(&home)?);}
        let mut profiles=media_runtime::verified_profiles(&home,cfg.contribution.comfyui_url.as_deref(),cfg.contribution_percent);
        profiles.retain(|profile|cfg.contribution.operations.contains(&media_runtime::profile_operation(profile)));
        let advertised=profiles.clone();
        if !flights.is_empty(){
            let standard:Value=serde_json::from_str(media_runtime::PROFILE).map_err(|e|e.to_string())?;
            profiles.retain(|p|p==crate::qwen_batch::ID || Some(p.as_str())==standard["id"].as_str());
        }
        if profiles.is_empty(){thread::sleep(Duration::from_secs(1));continue}
        let claim=match request(&server,&id,&cfg.device_id,"claim",json!({"profiles":profiles,"advertised_profiles":advertised})) {
            Ok(v)=>v,Err(e)=>{eprintln!("Media claim: {e}");thread::sleep(Duration::from_secs(2));continue}
        };
        let job=claim["job"].clone();
        if job.is_null(){thread::sleep(Duration::from_millis(if flights.is_empty(){1000}else{250}));continue}
        if slot.is_none(){slot=Some(occupy_media_slot(&home)?)}
        let done=Arc::new(AtomicBool::new(false));let stopped=done.clone();
        let s=server.clone();let identity=id.clone();let node=cfg.device_id.clone();
        let lease=json!({"job_id":job["job_id"],"lease_token":job["lease_token"]});let pulse=lease.clone();
        let heartbeat=thread::spawn(move||{
            let mut seconds=0;while !stopped.load(Ordering::Acquire){thread::sleep(Duration::from_secs(1));seconds+=1;
                if seconds%30==0 {if let Err(e)=request(&s,&identity,&node,"heartbeat",pulse.clone()){eprintln!("Media lease heartbeat: {e}")}}
            }
        });
        if !image_job(&job) {
            // Video and editing remain exclusive; no image flight can coexist here.
            drop(renderer.take());
            let result=execute(&server,&cfg,&id,&job,Some(&warm.owner));
            done.store(true,Ordering::Release);let _=heartbeat.join();
            if let Err(e)=result {eprintln!("Media job failed: {e}");if !home.join("media/pending-completion.json").exists(){let _=request(&server,&id,&cfg.device_id,"fail",lease);}}
            continue
        }
        if renderer.is_none(){
            match Renderer::start(&home){Ok(r)=>renderer=Some(r),Err(e)=>{
                done.store(true,Ordering::Release);let _=heartbeat.join();let _=request(&server,&id,&cfg.device_id,"fail",lease);return Err(e)
            }}
        }
        let endpoint=renderer.as_ref().unwrap().endpoint.clone();
        renderer.as_mut().unwrap().dirty=true;
        let job_root=jobs.join(uuid::Uuid::new_v4().to_string());
        let root=job_root.clone();let cfg=cfg.clone();let id=id.clone();let home=home.clone();
        let task=thread::spawn(move||{
            let record=uuid::Uuid::new_v4().to_string();let started=std::time::Instant::now();
            let _=record_media_activity(&home,&record,&job,"running",None);
            let result=isolated_execute(&server,&cfg,&id,&job,&root,&endpoint);
            let _=record_media_activity(&home,&record,&job,if result.is_ok(){"completed"}else{"failed"},Some(started.elapsed().as_millis() as u64));
            done.store(true,Ordering::Release);let _=heartbeat.join();
            if result.is_err()&&!root.join("media/pending-completion.json").exists(){let _=request(&server,&id,&cfg.device_id,"fail",lease);}
            result
        });
        flights.push(Flight{task:Some(task),root:job_root});
    }
}

#[cfg(test)] mod tests {
 use super::*;
 #[test] fn only_qualified_text_images_share_the_renderer(){
  let p:Value=serde_json::from_str(media_runtime::PROFILE).unwrap();
  assert!(image_job(&json!({"profile_id":p["id"],"quote":{"operation":"text_to_image"}})));
  assert!(!image_job(&json!({"profile_id":p["id"],"quote":{"operation":"image_edit"}})));
  assert!(!image_job(&json!({"profile_id":"other-model","quote":{"operation":"text_to_image"}})));
 }
 #[test] fn owner_job_limit_can_lower_but_never_enlarge_the_configured_ceiling(){
  let mut cfg=Config::default();assert_eq!(admission_limit(5,&cfg),5);
  cfg.max_jobs=Some(3);assert_eq!(admission_limit(5,&cfg),3);
  cfg.max_jobs=Some(50);assert_eq!(admission_limit(5,&cfg),5);
  cfg.max_jobs=Some(0);assert_eq!(admission_limit(5,&cfg),0);
 }
 #[test] fn stale_images_are_reaped_but_pending_receipts_and_symlink_targets_survive(){
  use std::os::unix::fs::symlink;
  let base=std::env::temp_dir().join(format!("media-workspace-test-{}",uuid::Uuid::new_v4()));
  let jobs=base.join("jobs");let root=jobs.join(uuid::Uuid::new_v4().to_string());fs::create_dir_all(root.join("media/artifacts")).unwrap();
  let image=root.join("media/artifacts/image.png");fs::write(&image,b"network image").unwrap();
  let receipt=root.join("media/pending-completion.json");fs::write(&receipt,b"{}").unwrap();
  assert!(reap_workspace(&root,&jobs).is_err());assert!(image.exists());
  fs::remove_file(receipt).unwrap();reap_workspace(&root,&jobs).unwrap();assert!(!root.exists());
  let outside=base.join("user-files");fs::create_dir_all(&outside).unwrap();fs::write(outside.join("keep.png"),b"user").unwrap();
  let link=jobs.join(uuid::Uuid::new_v4().to_string());symlink(&outside,&link).unwrap();
  assert!(reap_workspace(&link,&jobs).is_err());assert!(outside.join("keep.png").exists());
  assert!(reap_workspace(&outside,&jobs).is_err());fs::remove_dir_all(base).unwrap();
 }
 #[test] fn idle_cleanup_clears_request_cache_but_keeps_models_and_does_not_touch_a_busy_renderer(){
  for busy in [false,true]{
   let server=tiny_http::Server::http("127.0.0.1:0").unwrap();let endpoint=format!("http://{}",server.server_addr());
   let handler=thread::spawn(move||{
    let mut request=server.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();assert_eq!(request.url(),"/queue");
    request.respond(tiny_http::Response::from_string(if busy {r#"{"queue_running":[1],"queue_pending":[]}"#}else{r#"{"queue_running":[],"queue_pending":[]}"#})).unwrap();
    if busy {assert!(server.recv_timeout(Duration::from_millis(100)).unwrap().is_none());return}
    for route in ["/history","/free"]{
     request=server.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();assert_eq!(request.url(),route);
     let mut body=String::new();request.as_reader().read_to_string(&mut body).unwrap();let v:Value=serde_json::from_str(&body).unwrap();
     if route=="/free"{assert_eq!(v,json!({"unload_models":false,"free_memory":true}));}else{assert_eq!(v,json!({"clear":true}));}
     request.respond(tiny_http::Response::from_string("{}")).unwrap();
    }
   });
   assert_eq!(clear_idle_cache(&endpoint).is_err(),busy);handler.join().unwrap();
  }
 }
 #[test] fn concurrent_users_keep_results_uploads_and_completions_separate(){
  use sha2::{Digest,Sha256};
  let barrier=Arc::new(std::sync::Barrier::new(3));
  let completed=Arc::new(std::sync::Mutex::new(Vec::new()));
  let mut tasks=Vec::new();
  for n in 0..3 {
   let barrier=barrier.clone();let completed=completed.clone();
   tasks.push(thread::spawn(move||{
    let home=std::env::temp_dir().join(format!("concurrent-image-test-{}",uuid::Uuid::new_v4()));
    fs::create_dir_all(home.join("media/artifacts")).unwrap();
    let artifact=home.join("media/artifacts/image.png");let bytes=format!("user-{n}-unique-result").into_bytes();
    let hash=hex::encode(Sha256::digest(&bytes));let job_id=format!("job-{n}");let token=format!("token-{n}");
    let mut cfg=Config::default();cfg.contribution.operations=vec![crate::contribution_contract::Operation::TextToImage];
    cfg.contribution.comfyui_url=Some("http://127.0.0.1:8188".into());
    let profile:Value=serde_json::from_str(media_runtime::PROFILE).unwrap();
    let job=json!({"job_id":job_id,"lease_token":token,"profile_id":profile["id"],"quote":{"operation":"text_to_image"},"prompt":format!("prompt-{n}")});
    execute_with(&cfg,&job,&home,"https://chat.example",|action,_,args|{
     if action=="generate"{
      barrier.wait();fs::write(&artifact,&bytes).unwrap();
      private_json(&home.join("media/verified.json"),&json!({"artifact":artifact,"sha256":hash,"bytes":bytes.len(),"duration_ms":n+100}))?;
     }else if action=="upload"{
      let file=args.windows(2).find(|a|a[0]=="--file").unwrap();assert_eq!(Path::new(&file[1]),artifact);
      assert_eq!(fs::read(&file[1]).unwrap(),bytes);
     }Ok(())
    },|action,body|{
     assert_eq!(body["job_id"],job_id);assert_eq!(body["lease_token"],token);
     if action=="reserve"{assert_eq!(body["metadata"]["sha256"],hash);}
     if action=="complete"{completed.lock().unwrap().push(job_id.clone());}
     Ok(json!({}))
    }).unwrap();
    assert!(!artifact.exists());assert!(!home.join("media/pending-completion.json").exists());
    fs::remove_dir_all(home).unwrap();
   }));
  }
  for task in tasks {task.join().unwrap();}
  let done=completed.lock().unwrap();assert_eq!(done.len(),3);
  assert!(done.contains(&"job-0".into())&&done.contains(&"job-1".into())&&done.contains(&"job-2".into()));
 }
}
