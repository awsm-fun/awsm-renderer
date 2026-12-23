# cloth: a compute simulation drawn by a vertex hook

A cloth hangs from a rail that slides sideways, in a wind that comes and goes.
The application simulates it in its own compute passes and writes positions and
normals to a GPU-written buffer; a custom material's vertex hook reads them, in
the geometry, shadow and motion-vector evaluations alike. No vertex passes
through the CPU, and there is no readback.

```
task cloth      # http://localhost:9094
```

Click to pause (a frame without a write has no motion), press `R` to hang the
cloth flat again (a jump, announced with `reset_gpu_written_buffer_history`).
`?aa=msaa` draws with MSAA in place of TAA.

- `src/simulate.wgsl`: the cloth, about 150 lines.
- `src/simulation.rs`: its buffers, pipelines and dispatches; nothing in it
  belongs to the renderer except the slice it writes to.
- `src/lib.rs`: the renderer's side: the buffer, the material, the bounds.

The contract is in
[contract-vertex.md](../../docs/dynamic-materials/contract-vertex.md#data-the-app-computes-on-the-gpu).
