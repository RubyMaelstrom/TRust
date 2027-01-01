// Chromium's versioned CDM ABI uses C++ virtual interfaces. This program only
// runs inside the Linux sandbox. One process and one CDM per MediaKeys.
// See native.rs for framing and limits. The socket on fd 1 is bidirectional.
#include <dlfcn.h>
#include <poll.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <unistd.h>

#include <algorithm>
#include <chrono>
#include <cstring>
#include <type_traits>
#include <vector>

#include "content_decryption_module.h"

namespace {
using Bytes = std::vector<uint8_t>;
using Clock = std::chrono::steady_clock;
constexpr size_t max_frame = 32 * 1024 * 1024;
constexpr char key_system[] = "com.widevine.alpha";
enum Command : uint32_t {
  Generate = 1,
  Update,
  Close,
  Certificate,
  Policy,
  Decrypt,
  OutputStatus,
  InitializeVideo,
  DecodeVideo,
  ResetVideo,
  StopVideo
};
enum Event : uint32_t {
  Ready,
  Resolve,
  Reject,
  PolicyResult,
  Message,
  Keys,
  Expiry,
  Closed,
  Block,
  QueryOutputs
};

void check(bool ok) {
  if (!ok) _exit(1);
}

void receive(void* p, size_t n) {
  if (n) check(recv(1, p, n, MSG_WAITALL) == ssize_t(n));
}

struct Request {
  Bytes bytes;
  size_t pos = 0;
  template <class T>
  T read() {
    check(sizeof(T) <= bytes.size() - pos);
    T value;
    memcpy(&value, bytes.data() + pos, sizeof(value));
    pos += sizeof(value);
    return value;
  }
  const uint8_t* take(uint32_t size) {
    check(size <= bytes.size() - pos);
    const auto* data = bytes.data() + pos;
    pos += size;
    return data;
  }
  uint32_t remaining() const { return bytes.size() - pos; }
};

struct Reply {
  Bytes data;
  Reply(Event event, uint32_t id) {
    word(event);
    word(id);
  }
  void append(const void* src, size_t len) {
    if (!len) return;
    check(src && len <= max_frame - data.size());
    auto* p = static_cast<const uint8_t*>(src);
    data.insert(data.end(), p, p + len);
  }
  void word(uint32_t n) { append(&n, sizeof(n)); }
  void blob(const void* p, uint32_t n) {
    word(n);
    append(p, n);
  }
  void emit() {
    const uint32_t size = data.size();
    check(send(1, &size, sizeof(size), MSG_NOSIGNAL) == sizeof(size));
    size_t off = 0;
    while (off < size) {
      auto n = send(1, data.data() + off, size - off, MSG_NOSIGNAL);
      check(n > 0);
      off += n;
    }
  }
};

class Buffer final : public cdm::Buffer {
  Bytes data;
  uint32_t size = 0;

 public:
  explicit Buffer(uint32_t capacity) : data(capacity) {}
  void Destroy() override { delete this; }
  uint32_t Capacity() const override { return data.size(); }
  uint8_t* Data() override { return data.data(); }
  void SetSize(uint32_t n) override {
    check(n <= Capacity());
    size = n;
  }
  uint32_t Size() const override { return size; }
};

class Output final : public cdm::DecryptedBlock {
  cdm::Buffer* data = nullptr;
  int64_t pts = 0;

 public:
  ~Output() override {
    if (data) data->Destroy();
  }
  void SetDecryptedBuffer(cdm::Buffer* buffer) override {
    check(!data);
    data = buffer;
  }
  cdm::Buffer* DecryptedBuffer() override { return data; }
  void SetTimestamp(int64_t t) override { pts = t; }
  int64_t Timestamp() const override { return pts; }
};

// CDM 12 exchanges a color space in addition to the frame layout.
class Picture final : public cdm::VideoFrame, public cdm::VideoFrame_2 {
  cdm::Buffer* data = nullptr;
  cdm::Size size{};
  int64_t pts = 0;
  cdm::VideoFormat format{};
  uint32_t offsets[3]{}, strides[3]{};
  cdm::ColorSpace color{2, 2, 2, cdm::ColorRange::kInvalid};

 public:
  ~Picture() override {
    if (data) data->Destroy();
  }
  void SetFormat(cdm::VideoFormat f) override { format = f; }
  cdm::VideoFormat Format() const override { return format; }
  void SetSize(cdm::Size s) override { size = s; }
  cdm::Size Size() const override { return size; }
  void SetFrameBuffer(cdm::Buffer* b) override {
    check(!data);
    data = b;
  }
  cdm::Buffer* FrameBuffer() override { return data; }
  void SetPlaneOffset(uint32_t i, uint32_t n) override {
    check(i < 3);
    offsets[i] = n;
  }
  uint32_t PlaneOffset(uint32_t i) override {
    check(i < 3);
    return offsets[i];
  }
  void SetStride(uint32_t i, uint32_t n) override {
    check(i < 3);
    strides[i] = n;
  }
  uint32_t Stride(uint32_t i) override {
    check(i < 3);
    return strides[i];
  }
  void SetTimestamp(int64_t t) override { pts = t; }
  int64_t Timestamp() const override { return pts; }
  void SetColorSpace(cdm::ColorSpace c) override { color = c; }

  // Send only the visible Y, U and V rows. Do not forward decoder padding.
  void pack(Reply& reply) {
    check(data && (format == cdm::kI420 || format == cdm::kYv12));
    check(size.width > 0 && size.width <= 8192 && size.height > 0 &&
          size.height <= 8192);
    reply.word(size.width);
    reply.word(size.height);
    reply.append(&pts, sizeof(pts));
    reply.append(&color, sizeof(color));
    reply.data.reserve(std::min(max_frame, size_t(data->Capacity()) + 28));
    for (unsigned i = 0; i < 3; ++i) {
      const size_t w = i ? (size.width + 1) / 2 : size.width;
      const size_t h = i ? (size.height + 1) / 2 : size.height;
      check(strides[i] >= w &&
            offsets[i] + (h - 1) * strides[i] + w <= data->Capacity());
      for (size_t y = 0; y < h; ++y)
        reply.append(data->Data() + offsets[i] + y * strides[i], w);
    }
  }
};

template <class Cdm>
class Host final : public Cdm::Host {
  using Status =
      std::conditional_t<Cdm::kVersion == 12, cdm::KeyStatus_2, cdm::KeyStatus>;
  using Info = std::conditional_t<Cdm::kVersion == 12, cdm::KeyInformation_2,
                                  cdm::KeyInformation>;
  struct Timer {
    Clock::time_point when;
    void* context;
  };
  std::vector<Timer> timers;
  bool challenge = false, storage = false;
  Cdm* cdm_ = nullptr;

 public:
  static void* get(int version, void* self) {
    return version == Cdm::Host::kVersion
               ? static_cast<typename Cdm::Host*>(static_cast<Host*>(self))
               : nullptr;
  }
  cdm::Buffer* Allocate(uint32_t n) override {
    return n && n <= max_frame ? new Buffer(n) : nullptr;
  }
  void SetTimer(int64_t ms, void* context) override {
    check(timers.size() < 256);
    timers.push_back({Clock::now() + std::chrono::milliseconds(
                                         std::clamp<int64_t>(ms, 0, INT32_MAX)),
                      context});
  }
  double GetCurrentWallTime() override {
    return std::chrono::duration<double>(
               std::chrono::system_clock::now().time_since_epoch())
        .count();
  }
  void OnInitialized(bool ok) override {
    check(ok);
    Reply(Ready, Cdm::kVersion).emit();
  }
  void OnResolveKeyStatusPromise(uint32_t id, Status status) override {
    Reply r(PolicyResult, id);
    r.word(static_cast<uint32_t>(status));
    r.emit();
  }
  void OnResolveNewSessionPromise(uint32_t id, const char* s,
                                  uint32_t n) override {
    Reply r(Resolve, id);
    r.append(s, n);
    r.emit();
  }
  void OnResolvePromise(uint32_t id) override { Reply(Resolve, id).emit(); }
  void OnRejectPromise(uint32_t id, cdm::Exception e, uint32_t, const char*,
                       uint32_t) override {
    Reply r(Reject, id);
    r.word(e);
    r.emit();
  }
  void OnSessionMessage(const char* s, uint32_t n, cdm::MessageType kind,
                        const char* data, uint32_t len) override {
    Reply r(Message, kind);
    r.blob(s, n);
    r.append(data, len);
    r.emit();
  }
  void OnSessionKeysChange(const char* s, uint32_t n, bool usable,
                           const Info* keys, uint32_t count) override {
    check(count <= 256);
    Reply r(Keys, usable);
    r.blob(s, n);
    for (uint32_t i = 0; i < count; i++) {
      r.word(static_cast<uint32_t>(keys[i].status));
      r.blob(keys[i].key_id, keys[i].key_id_size);
    }
    r.emit();
  }
  void OnExpirationChange(const char* s, uint32_t n, double time) override {
    Reply r(Expiry, 0);
    r.blob(s, n);
    r.append(&time, sizeof(time));
    r.emit();
  }
  void OnSessionClosed(const char* s, uint32_t n) override {
    Reply r(Closed, 0);
    r.append(s, n);
    r.emit();
  }
  // No persistent storage, identifiers, device attestation or protected
  // display path. Return unavailable asynchronously, outside CDM calls.
  void SendPlatformChallenge(const char*, uint32_t, const char*,
                             uint32_t) override {
    challenge = true;
  }
  void EnableOutputProtection(uint32_t) override {}
  void QueryOutputProtectionStatus() override { Reply(QueryOutputs, 0).emit(); }
  void OnDeferredInitializationDone(cdm::StreamType, cdm::Status) override {}
  cdm::FileIO* CreateFileIO(cdm::FileIOClient*) override { return nullptr; }
  void RequestStorageId(uint32_t) override { storage = true; }
  // Added in Host_11.
  void ReportMetrics(cdm::MetricName, uint64_t) {}

  void initialize_video(Request& r) {
    std::conditional_t<Cdm::kVersion == 12, cdm::VideoDecoderConfig_3,
                       cdm::VideoDecoderConfig_2> config{};
    if constexpr (Cdm::kVersion == 12)
      config.color_space = {2, 2, 2, cdm::ColorRange::kInvalid};
    config.codec = static_cast<cdm::VideoCodec>(r.read<uint32_t>());
    config.profile = static_cast<cdm::VideoCodecProfile>(r.read<uint32_t>());
    config.format = cdm::kI420;
    config.coded_size = {r.read<int32_t>(), r.read<int32_t>()};
    config.encryption_scheme =
        static_cast<cdm::EncryptionScheme>(r.read<uint32_t>());
    config.extra_data_size = r.remaining();
    if (config.extra_data_size)
      config.extra_data = r.bytes.data() + r.pos;
    Reply(Block, cdm_->InitializeVideoDecoder(config)).emit();
  }
  void sample(Request& r, bool video) {
    cdm::InputBuffer_2 in{};
    std::vector<cdm::SubsampleEntry> subs;
    // Empty input drains reordered pictures at end of stream.
    if (r.remaining()) {
      in.encryption_scheme =
          static_cast<cdm::EncryptionScheme>(r.read<uint32_t>());
      in.timestamp = r.read<int64_t>();
      if (in.encryption_scheme != cdm::EncryptionScheme::kUnencrypted) {
        in.key_id_size = r.read<uint32_t>();
        in.key_id = r.take(in.key_id_size);
        in.iv_size = r.read<uint32_t>();
        in.iv = r.take(in.iv_size);
        in.pattern = {r.read<uint32_t>(), r.read<uint32_t>()};
        in.num_subsamples = r.read<uint32_t>();
        check(in.num_subsamples <= 65536);
        subs.resize(in.num_subsamples);
        for (auto& sub : subs) sub = r.read<cdm::SubsampleEntry>();
        in.subsamples = subs.empty() ? nullptr : subs.data();
      }
      in.data_size = r.remaining();
      in.data = r.take(in.data_size);
    }
    if (video) {
      Picture frame;
      auto status = cdm_->DecryptAndDecodeFrame(in, &frame);
      Reply result(Block, status);
      if (status == cdm::kSuccess) frame.pack(result);
      result.emit();
      return;
    }
    Output out;
    auto status = cdm_->Decrypt(in, &out);
    Reply result(Block, status);
    if (status == cdm::kSuccess) {
      auto* buffer = out.DecryptedBuffer();
      check(buffer && buffer->Size() == in.data_size);
      result.append(buffer->Data(), buffer->Size());
    }
    result.emit();
  }
  void handle(Request& r) {
    auto op = r.read<uint32_t>(), id = r.read<uint32_t>();
    switch (op) {
      case Generate: {
        auto type = static_cast<cdm::InitDataType>(r.read<uint32_t>());
        auto size = r.remaining();
        cdm_->CreateSessionAndGenerateRequest(id, cdm::kTemporary, type,
                                              r.take(size), size);
        break;
      }
      case Update:
      case Close: {
        auto n = r.read<uint32_t>();
        auto s = reinterpret_cast<const char*>(r.take(n));
        auto size = r.remaining();
        if (op == Close)
          cdm_->CloseSession(id, s, n);
        else
          cdm_->UpdateSession(id, s, n, r.take(size), size);
        break;
      }
      case Certificate: {
        auto size = r.remaining();
        cdm_->SetServerCertificate(id, r.take(size), size);
        break;
      }
      case Policy:
        cdm_->GetStatusForPolicy(
            id, {static_cast<cdm::HdcpVersion>(r.read<uint32_t>())});
        break;
      case Decrypt:
        sample(r, false);
        break;
      case InitializeVideo:
        initialize_video(r);
        break;
      case DecodeVideo:
        sample(r, true);
        break;
      case ResetVideo:
        cdm_->ResetDecoder(cdm::kStreamTypeVideo);
        break;
      case StopVideo:
        cdm_->DeinitializeDecoder(cdm::kStreamTypeVideo);
        break;
      case OutputStatus:
        // No protected display path. The browser reports its actual links.
        cdm_->OnQueryOutputProtectionStatus(
            id ? cdm::kQuerySucceeded : cdm::kQueryFailed, id,
            cdm::kProtectionNone);
        break;
      default:
        check(false);
    }
  }
  bool run(decltype(&CreateCdmInstance) create) {
    cdm_ = static_cast<Cdm*>(
        create(Cdm::kVersion, key_system, sizeof(key_system) - 1, get, this));
    if (!cdm_) return false;
    cdm_->Initialize(false, false, false);
    Request request;
    while (true) {
      if (storage) {
        storage = false;
        cdm_->OnStorageId(0, nullptr, 0);
      }
      if (challenge) {
        challenge = false;
        cdm_->OnPlatformChallengeResponse({});
      }
      int timeout = -1;
      if (!timers.empty()) {
        auto it =
            std::min_element(timers.begin(), timers.end(),
                             [](auto& a, auto& b) { return a.when < b.when; });
        auto remaining = it->when - Clock::now();
        if (remaining <= Clock::duration::zero()) {
          void* p = it->context;
          timers.erase(it);
          cdm_->TimerExpired(p);
          continue;
        }
        timeout =
            std::chrono::ceil<std::chrono::milliseconds>(remaining).count();
      }
      pollfd socket{1, POLLIN, 0};
      auto count = poll(&socket, 1, timeout);
      check(count >= 0);
      if (!count) continue;
      uint32_t size;
      auto n = recv(1, &size, sizeof(size), MSG_WAITALL);
      if (!n) break;
      check(n == sizeof(size) && size >= 8 && size <= max_frame);
      request.bytes.resize(size);
      request.pos = 0;
      receive(request.bytes.data(), size);
      handle(request);
    }
    cdm_->Destroy();
    return true;
  }
};

}  // namespace

int main() {
  const rlimit memory{512ul << 20, 512ul << 20}, zero{0, 0};
  check(!setrlimit(RLIMIT_AS, &memory) && !setrlimit(RLIMIT_CORE, &zero));
  void* lib = dlopen("/cdm.so", RTLD_NOW | RTLD_LOCAL);
  check(lib);
  auto init = reinterpret_cast<decltype(&InitializeCdmModule_4)>(
      dlsym(lib, "InitializeCdmModule_4"));
  auto create = reinterpret_cast<decltype(&CreateCdmInstance)>(
      dlsym(lib, "CreateCdmInstance"));
  auto done = reinterpret_cast<decltype(&DeinitializeCdmModule)>(
      dlsym(lib, "DeinitializeCdmModule"));
  check(init && create && done);
  init();
  bool ok = Host<cdm::ContentDecryptionModule_12>().run(create) ||
            Host<cdm::ContentDecryptionModule_11>().run(create) ||
            Host<cdm::ContentDecryptionModule_10>().run(create);
  done();
  return ok ? 0 : 1;
}
