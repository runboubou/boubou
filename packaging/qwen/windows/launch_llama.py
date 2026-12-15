"""Check placement in the Windows T1 llama.cpp startup report."""

import re


def _startup_port(stream):
    # b11960's "offloaded" count reflects the requested layers. Check the
    # selected device and its allocated model buffer independently.
    found = selected = full = allocated = mapped = loaded = False
    while raw := stream.readline(65536):
        if not raw.endswith(b"\n"):
            break
        line = raw.rstrip(b"\r\n")
        if line.startswith(b"ggml_cuda_init:"):
            if found or not re.fullmatch(rb"ggml_cuda_init: found 1 CUDA devices \(Total VRAM: [1-9]\d* MiB\):", line):
                break
            found = True
        elif line.startswith(b"  Device ") and not line.startswith(b"  Device 0: "):
            break
        elif line.startswith(b"llama_prepare_model_devices:"):
            device = rb"llama_prepare_model_devices: using device CUDA0 \(.+\) \([^)]+\) - \d+ MiB free"
            if selected or not re.fullmatch(device, line):
                break
            selected = True
        elif line.startswith(b"load_tensors: offloaded"):
            if full or line != b"load_tensors: offloaded 33/33 layers to GPU":
                break
            full = True
        elif line.startswith(b"load_tensors: offloading"):
            # b11960 caps this preliminary count at 32 before subtracting the output.
            if line not in (b"load_tensors: offloading output layer to GPU",
                            b"load_tensors: offloading 31 repeating layers to GPU"):
                break
        elif line.startswith(b"load_tensors:") and b"model buffer size" in line:
            # The input embedding stays on CPU. The tied output gets its own
            # GPU copy, so CUDA must hold at least the pinned GGUF payload.
            if not mapped and re.fullmatch(rb"load_tensors: +CPU_Mapped model buffer size = +497\.31 MiB", line):
                mapped = True
                continue
            size = re.fullmatch(rb"load_tensors: +CUDA0 model buffer size = +(\d{1,8}\.\d\d) MiB", line)
            if allocated or not size or float(size[1]) < 2603.50:
                break
            allocated = True
        elif line == b"srv  server_run_i: model loaded":
            if loaded or not (found and selected and full and allocated):
                break
            loaded = True
        elif line.startswith(b"srv  server_on_li:"):
            address = re.fullmatch(rb"srv  server_on_li: listening on http://127\.0\.0\.1:([1-9]\d{0,4})", line)
            if loaded and address and int(address[1]) <= 65535:
                return int(address[1])
            break
    raise RuntimeError("Could not confirm full Windows T1 offload to CUDA0")
