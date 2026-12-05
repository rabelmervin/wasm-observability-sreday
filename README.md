# wasm-observability

OpenTelemetry for WebAssembly components on wasmCloud v2, using `wasi:otel`.

Two components (router, app-a), each built in two variants: `blind` (no telemetry) and
`otel` (spans and logs through `wasi:otel`).

## Prerequisites

- Rust 1.100.0 with `wasm32-wasip2`
- wash 2.12.2
- Docker, kind, kubectl, helm
- oras, nats CLI

```bash
rustup toolchain install 1.100.0 --target wasm32-wasip2
curl -fsSL https://wasmcloud.com/sh | bash
```

## Setup

### 1. Build

```bash
(cd components/router && wash build --skip-fetch)
(cd components/app-a  && wash build --skip-fetch)
ls -lh components/build/
```

Output: `router-blind.wasm`, `router-otel.wasm`, `app-a-blind.wasm`, `app-a-otel.wasm`.

### 2. Start the observability stack

```bash
docker compose up -d
```

### 3. Create the cluster and install the operator

```bash
kind create cluster --name sreday

helm install wasmcloud \
  oci://ghcr.io/wasmcloud/charts/runtime-operator \
  --version 2.12.2 \
  --namespace wasmcloud \
  --create-namespace \
  --set global.tls.enabled=false \
  --set gateway.enabled=false \
  --set-json 'runtime.hostGroups=[]'

kubectl rollout status deployment/runtime-operator -n wasmcloud
```

### 4. Port-forward the scheduler NATS (separate terminal)

```bash
kubectl port-forward -n wasmcloud svc/nats 4223:4222
```

### 5. Start the data NATS

```bash
docker run -d --restart=always --name sreday-nats-data -p 4224:4222 nats:2.12.15-alpine -js
nats --server nats://localhost:4224 kv add app-a --storage=file --history=1
```

### 6. Start the registry and push

```bash
docker run -d --restart=always -p 5001:5000 --name sreday-registry registry:2.8.3

cd components/build

oras push localhost:5001/sreday/router:blind \
  router-blind.wasm:application/vnd.module.wasm.content.layer.v1+wasm --plain-http
oras push localhost:5001/sreday/app-a:blind \
  app-a-blind.wasm:application/vnd.module.wasm.content.layer.v1+wasm --plain-http
oras push localhost:5001/sreday/router:otel \
  router-otel.wasm:application/vnd.module.wasm.content.layer.v1+wasm --plain-http
oras push localhost:5001/sreday/app-a:otel \
  app-a-otel.wasm:application/vnd.module.wasm.content.layer.v1+wasm --plain-http

cd ../..
```

### 7. Start the wasmCloud host (separate terminal)

```bash
OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4317 \
OTEL_SERVICE_NAME=wasmcloud-host \
OTEL_METRIC_EXPORT_INTERVAL=10000 \
wash host \
  --host-group sreday \
  --scheduler-nats-url nats://localhost:4223 \
  --data-nats-url nats://localhost:4224 \
  --http-addr 0.0.0.0:8000 \
  --allow-insecure-registries \
  --wasi-otel
```

```bash
kubectl get hosts -A        # READY True
```

## Run

### Deploy

```bash
kubectl apply -f platform/k8s/workload-blind.yaml    # without wasi:otel
kubectl apply -f platform/k8s/workload-otel.yaml     # with wasi:otel
```

Both files define the same workload; applying one replaces the other.

### Call it

```bash
curl -i -X POST localhost:8000/invoice
curl -i -X POST "localhost:8000/invoice?fail=error"    # vendor 503 -> 502
curl -i -X POST "localhost:8000/invoice?fail=slow"     # vendor takes 2 s
curl -i -X POST "localhost:8000/invoice?fail=panic"    # app-a panics -> 500
```

The otel build returns an `x-trace-id` header.

### Observe

Grafana: http://localhost:3000

- **From the host** row: filled with either build.
- **From inside the components** row: empty with the blind build, filled with the otel build.
- Explore → Tempo: paste an `x-trace-id` to open the trace.

## Cleanup

```bash
kubectl delete workloaddeployment sreday-demo
kind delete cluster --name sreday
docker rm -f sreday-registry sreday-nats-data
docker compose down -v
```

## Generate traffic

Sends a normal request and a failing one (`?fail=error`) every 0.5 s and prints the status
codes. Ctrl+C to stop.

```bash
while true; do
  curl -s -o /dev/null -w "%{http_code} " -X POST localhost:8000/invoice -d '{"amount":120}'
  curl -s -o /dev/null -w "%{http_code} " -X POST "localhost:8000/invoice?fail=error" -d '{"amount":120}'
  sleep 0.5
done
```
