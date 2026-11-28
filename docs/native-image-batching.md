# Native Qwen image batching on Linux

This operator opt-in runs separate users' compatible image requests through one
vLLM-Omni request batch. It does not create five model replicas. Requests arriving
during a running wave wait for the next wave. Video and image editing stay exclusive.

The profile is `qwen-image-bf16-batched-832x480-v1`: Qwen Image BF16, 832×480,
30 steps and CFG 4.0. It is distinct from the existing ComfyUI FP8 profile.
The operator must register this exact profile and approve the node's image capacity.
Workers cannot increase the server's capacity policy.

The pinned ARM64 engine image and Hugging Face checkpoint revision are in
`workers/media/qwen_batch.py`. The checkpoint manifest is pinned by its canonical
SHA-256. Models belong under the contributor home at
`media/qwen-batch/models/Qwen-Image`. The matching `config.json` and qualified
`verified.json` belong in `media/qwen-batch`; verification records the runner hash,
memory cap and tested maximum batch. At least 80 GiB of contributed memory is required.
Provision and qualify the pinned runtime before enabling this opt-in. It does not
download models or create a qualification certificate automatically.

Enable both `OPENGPU_MEDIA_QWEN_BATCH=1` and
`OPENGPU_MEDIA_IMAGE_CONCURRENCY=5` on the media node agent and its CLI child.
The CLI and node agent must contain this implementation. Defaults on other nodes,
including Windows and macOS, remain unchanged.

The worker warms the owned renderer before polling. Native readiness requires a
live process and the matching certificate. Idle image work retains model weights.
Every request has its own signed lease, heartbeat, UUID workspace, verification
receipt, scoped upload ticket and completion record. Image bytes are removed after
upload; small recovery metadata survives until completion is acknowledged. Uploads
retry bounded transient busy responses using the same scoped ticket.

The container mounts only its read-only model directory, bootstrap and serving
lease. Its API binds to loopback. The owner checks its parent process identity;
the container also exits if the serving lease expires. Cleanup verifies ownership.
Pause drains existing jobs before the renderer is stopped.

On a GB10 with 128 GB unified memory, five distinct prompts completed in one GPU
batch in 311.06 seconds. A single request with the same settings took 186.58 seconds.
These are initial qualification measurements, not sustained-load guarantees. Model
startup took about ten minutes and is excluded from those request measurements.
Keep the engine warm for live serving. Per-request elapsed time remains telemetry;
it must not reprice a stored output quote.

Validation: Linux Rust worker and agent builds; batch admission and lease-isolation
tests; Python tests for distinct prompt/seed/output mapping and endpoint isolation;
real GPU batch logging and checksum-verified uploads for synthetic requesters.

The engine's [request batching design](https://docs.vllm.ai/projects/vllm-omni/en/latest/design/feature/diffusion_continuous_batching/)
describes compatibility constraints. This integration uses request waves, not the
experimental step-level continuous scheduler.

Switching to video or editing unloads the image model. Its next warm-up can take
about ten minutes again. Owned exclusive models are unloaded before image loading.
