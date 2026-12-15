import AppKit
import PolarTmuxHostClient
import SwiftUI
import UniformTypeIdentifiers

@MainActor
public struct FileBrowserPane: View {
    private let request: (PolarTmuxJSONValue) async throws -> PolarTmuxJSONValue

    @State private var hosts: [Host] = []
    @State private var orders: [SortOption] = []
    @State private var order = ""
    @State private var location = Location(target_id: "", path: "/")
    @State private var pathDraft = "/"
    @State private var selection: String?
    @State private var rows: [Row] = []
    @State private var snapshot: String?
    @State private var trail: PolarTmuxJSONValue?
    @State private var canBack = false
    @State private var canForward = false
    @State private var hasMore = false
    @State private var query = ""
    @State private var hidden = false
    @FocusState private var searchFocused: Bool
    @FocusState private var tableFocused: Bool
    @State private var historyCursor: HistoryCursor?
    @State private var history = false
    @State private var downloadFolder = ""
    @State private var customDownloadFolder = false
    @State private var loading = false
    @State private var message: String?
    @State private var transferID: String?
    @State private var revealName: String?
    @State private var task: Task<Void, Never>?
    @State private var generation = 0
    @State private var uploadReview: UploadReview?
    @State private var uploadFilename = ""
    @State private var editedNotification: String?
    @State private var notifyOriginalSession = false

    public init(location: StationPaneContentV1.FileBrowserLocation? = nil, request: @escaping (PolarTmuxJSONValue) async throws -> PolarTmuxJSONValue) {
        self.request = request
        if let location {
            _location = State(initialValue: Location(target_id: location.target_id, path: location.path))
        }
    }

    public var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Picker("View", selection: $history) {
                Text("Remote files").tag(false)
                Text("Download history").tag(true)
            }
            .pickerStyle(.segmented)
            .labelsHidden()
            .disabled(transferID != nil)
            if !history {
                directoryToolbar.disabled(transferID != nil)
            } else {
                downloadFolderBar.disabled(loading)
                HStack {
                    if let row = rows.first(where: { $0.id == selection }) {
                        if row.local != nil {
                            Button("Open With…") { openWith(row) }
                            Button("Upload a Copy…") { prepareUpload(downloadID: row.id) }
                        } else if let upload = row.upload, upload.canRetryNotification {
                            Button("Check or Retry Notification") { retryNotification(upload) }
                        }
                    }
                    Spacer()
                    Button { refresh() } label: { Image(systemName: "arrow.clockwise") }
                        .help("Refresh history")
                }.disabled(loading)
            }
            Table(rows, selection: $selection) {
                TableColumn("Name") { row in
                    Label(row.name, systemImage: row.icon)
                        .lineLimit(1)
                }
                TableColumn(history ? "Transfer" : "Type · Modified") { row in
                    Text(row.detail).lineLimit(1).truncationMode(.middle).help(row.detail)
                }
                TableColumn(history ? "When" : "Size") { row in
                    if let date = row.date {
                        Text(date, format: .dateTime.month().day().hour().minute())
                            .lineLimit(1).help(date.formatted())
                    } else if let size = row.size {
                        Text(ByteCountFormatter.string(fromByteCount: size, countStyle: .file))
                    }
                }
                .width(history ? 130 : 75)
            }
            .focused($tableFocused)
            .contextMenu(forSelectionType: String.self) { ids in
                if let row = rows.first(where: { ids.contains($0.id) }) {
                    Button("Open") { open(row) }
                    Button("Copy Remote Path") { copyPath(row.source.path) }
                    if let local = row.local { Button("Copy Local Path") { copyPath(local) } }
                    if row.canDownload { Button("Download To…") { chooseDownload(row) } }
                    if row.local != nil {
                        Button("Open With…") { openWith(row) }
                        Button("Show in Finder") { reveal(row) }
                        Button("Show Remote Directory") { showRemote(row) }
                        Button("Upload a Copy…") { prepareUpload(downloadID: row.id) }
                    } else if let upload = row.upload {
                        Button("Show Remote Directory") { showRemote(row) }
                        if upload.canRetryNotification {
                            Button("Check or Retry Notification") { retryNotification(upload) }
                        }
                    }
                }
            } primaryAction: { ids in
                if let row = rows.first(where: { ids.contains($0.id) }) { open(row) }
            }
            .disabled(transferID != nil)
            .overlay {
                if rows.isEmpty && !loading && message == nil {
                    Text(history ? "No transfers" : (location.target_id.isEmpty ? "Choose an SSH host" : "No files to show"))
                        .foregroundStyle(.secondary)
                        .allowsHitTesting(false)
                }
            }
            HStack {
                if loading { ProgressView().controlSize(.small) }
                if let message { Text(message).font(.caption).foregroundStyle(.secondary).textSelection(.enabled) }
                Spacer()
                if let transferID {
                    Button("Cancel Transfer") { cancelTransfer(transferID) }
                } else if history ? historyCursor != nil : hasMore {
                    Button("Load more") { more() }.disabled(loading)
                }
                if transferID == nil, let row = rows.first(where: { $0.id == selection }) {
                    if row.canDownload {
                        Button("Download To…") { chooseDownload(row) }.disabled(loading)
                    }
                    if let upload = row.upload {
                        Button("Refresh Status") { refreshUpload(upload) }.disabled(loading)
                    } else {
                        Button("Open") { open(row) }.disabled(loading)
                    }
                }
            }
        }
        .padding(12)
        .sheet(item: $uploadReview) { review in
            uploadEditor(review)
                .interactiveDismissDisabled()
        }
        .onAppear { loadHosts() }
        .onDisappear { cancelRequest(); closeDirectory() }
        .onChange(of: history) { _, _ in
            rows = []
            selection = nil
            refresh()
        }
        .onKeyPress("f", phases: .down) { press in
            guard !history, press.modifiers == .command, transferID == nil else { return .ignored }
            searchFocused = true
            return .handled
        }

    }

    private var downloadFolderBar: some View {
        HStack(spacing: 8) {
            Label("Download folder", systemImage: "folder")
                .fixedSize()
            Text(downloadFolder.isEmpty ? "—" : (downloadFolder as NSString).abbreviatingWithTildeInPath)
                .lineLimit(1).truncationMode(.middle)
                .frame(maxWidth: .infinity, alignment: .leading)
                .foregroundStyle(.secondary).help(downloadFolder).textSelection(.enabled)
            Button("Change…") {
                let panel = NSOpenPanel()
                panel.canChooseFiles = false
                panel.canChooseDirectories = true
                panel.canCreateDirectories = true
                panel.allowsMultipleSelection = false
                panel.prompt = "Choose Folder"
                panel.message = "Save future remote files here. Existing downloads stay where they are."
                if !downloadFolder.isEmpty { panel.directoryURL = URL(fileURLWithPath: downloadFolder, isDirectory: true) }
                panel.begin { result in
                    guard result == .OK, let folder = panel.url, history else { return }
                    submit(["kind": .string("set_download_directory"), "path": .string(folder.path)], receive: acceptFolder)
                }
            }.accessibilityLabel("Change download folder")
            Button("Reset") {
                submit(["kind": .string("reset_download_directory")], receive: acceptFolder)
            }.disabled(!customDownloadFolder).help("Restore the default download folder")
        }
    }

    private func acceptFolder(_ reply: Reply) {
        downloadFolder = reply.download_directory ?? ""
        customDownloadFolder = reply.custom_directory == true
    }

    private var directoryToolbar: some View {
        VStack(spacing: 6) {
            HStack(spacing: 6) {
                Button { browse("back") } label: { Image(systemName: "chevron.left") }
                    .help("Back").accessibilityLabel("Back").disabled(!canBack || loading)
                Button { browse("forward") } label: { Image(systemName: "chevron.right") }
                    .help("Forward").accessibilityLabel("Forward").disabled(!canForward || loading)
                Button { parentDirectory() } label: { Image(systemName: "arrow.up") }
                    .help("Parent directory").disabled(location.path == "/" || location.target_id.isEmpty)
                Button { refresh() } label: { Image(systemName: "arrow.clockwise") }
                    .help("Refresh").disabled(location.target_id.isEmpty)
                Picker("Host", selection: Binding(get: { location.target_id }, set: { id in
                    if !id.isEmpty { browse("visit", to: Location(target_id: id, path: "/")) }
                })) {
                    if location.target_id.isEmpty { Text("Choose host").tag("") }
                    ForEach(hosts) { host in Text(host.name).tag(host.id) }
                }.labelsHidden().frame(maxWidth: 155)
                TextField("Remote path", text: $pathDraft).onSubmit {
                    browse("visit", to: Location(target_id: location.target_id, path: pathDraft))
                }
                Button { copyPath(location.path) } label: { Image(systemName: "doc.on.doc") }
                    .help("Copy directory path").accessibilityLabel("Copy directory path").disabled(snapshot == nil)
            }
            HStack(spacing: 6) {
                TextField("Search this directory", text: Binding(get: { query }, set: { text in
                    query = text
                    browse("filter")
                }))
                .textFieldStyle(.roundedBorder)
                .focused($searchFocused)
                .onExitCommand {
                    if !query.isEmpty { query = ""; browse("filter") }
                    tableFocused = true
                }
                Toggle(isOn: Binding(get: { hidden }, set: { show in
                    hidden = show
                    browse("filter")
                })) { Image(systemName: hidden ? "eye" : "eye.slash") }
                    .toggleStyle(.button).accessibilityLabel("Show hidden files")
                    .help(hidden ? "Hide hidden files" : "Show hidden files")
                if !orders.isEmpty {
                    Picker("Sort by", selection: Binding(get: { order }, set: { value in
                        guard value != order else { return }
                        order = value
                        browse("filter")
                    })) {
                        ForEach(orders) { item in Text(item.label).tag(item.id) }
                    }.labelsHidden().fixedSize().help("Sort this directory")
                }
                Button("Upload…") { chooseUpload() }.disabled(loading)
            }.disabled(snapshot == nil)
        }
    }

    private func copyPath(_ path: String) {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(path, forType: .string)
    }

    private func loadHosts() {
        submit(["kind": .string("hosts")]) { payload in
            hosts = payload.hosts ?? []
            orders = payload.orders ?? []
            if !orders.contains(where: { $0.id == order }) { order = orders.first?.id ?? "" }
            if location.target_id.isEmpty, let recent = payload.recent { location = recent }
            if history || !location.target_id.isEmpty { refresh() }
        }
    }

    private func cancelRequest() {
        generation += 1
        task?.cancel()
        task = nil
        loading = false
    }

    private func closeDirectory() {
        guard let cursor = snapshot else { return }
        snapshot = nil
        hasMore = false
        Task { _ = try? await request(.object(["kind": .string("close_directory"), "cursor": .string(cursor)])) }
    }

    private func refresh() {
        pathDraft = location.path
        cancelRequest()
        historyCursor = nil
        if history {
            closeDirectory()
            submit(["kind": .string("history")]) { accept($0, append: false) }
        } else if !location.target_id.isEmpty {
            browse(revealName != nil || trail == nil ? "visit" : "refresh")
            revealName = nil
        }
    }

    private func browse(_ action: String, to destination: Location? = nil) {
        let folder = destination ?? location
        guard !folder.target_id.isEmpty, !history, transferID == nil else { return }
        var command: [String: PolarTmuxJSONValue] = [
            "kind": .string("browse"), "action": .string(action), "location": folder.wire,
            "query": .string(query), "hidden": .bool(hidden)
        ]
        command["trail"] = trail
        if let snapshot { command["snapshot"] = .string(snapshot) }
        if let revealName { command["reveal"] = .string(revealName) }
        if let row = rows.first(where: { $0.id == selection }) { command["selection"] = .string(row.name) }
        if !order.isEmpty { command["order"] = .string(order) }
        if action == "more" { command["offset"] = .number(Double(rows.count)) }
        submit(command) { reply in accept(reply, append: action == "more") }
    }

    private func more() {
        if let historyCursor, history {
            submit(["kind": .string("history"), "before": historyCursor.wire]) { accept($0, append: true) }
        } else if hasMore {
            browse("more")
        }
    }

    private func submit(_ value: [String: PolarTmuxJSONValue], transfer: String? = nil, receive: @escaping @MainActor (Reply) -> Void) {
        cancelRequest()
        let current = generation
        transferID = transfer
        loading = true
        message = transfer == nil ? nil : "Transferring…"
        task = Task { @MainActor in
            do {
                let result = try await request(.object(value))
                let reply = try JSONDecoder().decode(Reply.self, from: JSONEncoder().encode(result))
                guard generation == current else {
                    if let cursor = reply.snapshot, cursor != snapshot {
                        _ = try? await request(.object(["kind": .string("close_directory"), "cursor": .string(cursor)]))
                    }
                    return
                }
                loading = false
                transferID = nil
                receive(reply)
            } catch {
                guard generation == current else { return }
                loading = false
                transferID = nil
                pathDraft = location.path
                message = error.localizedDescription
            }
        }
    }

    private func accept(_ reply: Reply, append: Bool) {
        let updates: [Row]
        if history {
            acceptFolder(reply)
            let downloads = (reply.downloads ?? []).map(Row.init)
            let uploads = reply.uploads ?? []
            if let order = reply.order, !order.isEmpty {
                var files = downloads.makeIterator()
                var receipts = uploads.makeIterator()
                updates = order.compactMap { cursor in
                    if cursor.upload == true {
                        return receipts.next().map { Row($0, date: cursor.date) }
                    }
                    return files.next()
                }
            } else {
                updates = uploads.map { Row($0) } + downloads
            }
            historyCursor = reply.next
        } else if let folder = reply.location {
            updates = (reply.entries ?? []).map { Row($0, folder: folder) }
            if snapshot != reply.snapshot { closeDirectory() }
            location = folder
            pathDraft = folder.path
            snapshot = reply.snapshot
            trail = reply.trail
            canBack = reply.can_back == true
            canForward = reply.can_forward == true
            hasMore = reply.more == true
            query = reply.query ?? ""
        } else {
            return
        }
        if append {
            let seen = Set(rows.map(\.id))
            rows.append(contentsOf: updates.filter { !seen.contains($0.id) })
        } else {
            rows = updates
            selection = reply.selected_path
            message = reply.notice
        }
    }

    private func parentDirectory() {
        let parent = (location.path as NSString).deletingLastPathComponent
        browse("visit", to: Location(target_id: location.target_id, path: parent.isEmpty ? "/" : parent))
    }

    private func open(_ row: Row) {
        if let upload = row.upload {
            refreshUpload(upload)
        } else if row.local != nil {
            guard let file = localFile(row) else { return }
            if !NSWorkspace.shared.open(file) {
                message = "Could not open " + file.path
            }
        } else if row.kind == "directory" {
            browse("visit", to: row.source)
        } else if row.canDownload {
            download(row, to: nil)
        }
    }

    private func chooseDownload(_ row: Row) {
        let panel = NSSavePanel()
        panel.nameFieldStringValue = row.name
        panel.prompt = "Download"
        panel.message = "Choose a new file name. Existing files are kept."
        panel.begin { result in
            guard result == .OK, let url = panel.url, transferID == nil else { return }
            download(row, to: url)
        }
    }

    private func download(_ row: Row, to destination: URL?) {
        let id = UUID().uuidString
        var action: [String: PolarTmuxJSONValue] = [
            "kind": .string("download"), "location": row.source.wire, "transfer_id": .string(id)
        ]
        if let destination { action["save_to"] = .string(destination.path) }
        submit(action, transfer: id) { reply in
            guard let copy = reply.download else { return }
            message = "Downloaded"
            if destination == nil { open(Row(copy)) }
        }
    }

    private func cancelTransfer(_ id: String) {
        Task { @MainActor in
            do {
                _ = try await request(.object(["kind": .string("cancel_transfer"), "id": .string(id)]))
                if transferID == id { message = "Cancelling…" }
            } catch {
                if transferID == id { message = error.localizedDescription }
            }
        }
    }

    private func localFile(_ row: Row) -> URL? {
        guard let path = row.local else { return nil }
        guard FileManager.default.fileExists(atPath: path) else {
            message = "Missing local copy · " + path
            return nil
        }
        return URL(fileURLWithPath: path)
    }

    private func openWith(_ row: Row) {
        guard let file = localFile(row) else { return }
        let panel = NSOpenPanel()
        panel.directoryURL = URL(fileURLWithPath: "/Applications")
        panel.allowedContentTypes = [.applicationBundle]
        panel.prompt = "Open With"
        panel.begin { result in
            guard result == .OK, let app = panel.url else { return }
            NSWorkspace.shared.open([file], withApplicationAt: app, configuration: .init()) { _, error in
                if let error { Task { @MainActor in message = error.localizedDescription } }
            }
        }
    }

    private func reveal(_ row: Row) {
        guard let file = localFile(row) else { return }
        NSWorkspace.shared.activateFileViewerSelecting([file])
    }

    private func showRemote(_ row: Row) {
        guard hosts.contains(where: { $0.id == row.source.target_id }) else {
            message = "The original host is unavailable."
            return
        }
        revealName = (row.source.path as NSString).lastPathComponent
        location = Location(target_id: row.source.target_id, path: (row.source.path as NSString).deletingLastPathComponent)
        history = false
    }

    private func chooseUpload() {
        let destination = location.wire
        let panel = NSOpenPanel()
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        panel.begin { result in
            guard result == .OK, let url = panel.url else { return }
            submit(["kind": .string("prepare_local_upload"), "path": .string(url.path), "directory": destination]) {
                if let review = $0.review { presentUpload(review) }
            }
        }
    }

    private func prepareUpload(downloadID: String) {
        submit(["kind": .string("prepare_upload"), "download_id": .string(downloadID)]) {
            if let review = $0.review { presentUpload(review) }
        }
    }

    private func presentUpload(_ review: UploadReview) {
        uploadFilename = review.filename
        editedNotification = nil
        notifyOriginalSession = false
        uploadReview = review
    }

    private func notificationText(_ review: UploadReview) -> String {
        editedNotification ?? review.notification_prefix.map { $0 + uploadFilename } ?? review.notification_text ?? ""
    }

    private func uploadEditor(_ review: UploadReview) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Upload a Copy").font(.headline)
            Text("\(review.directory.target_id) · \(review.directory.path)")
                .foregroundStyle(.secondary).textSelection(.enabled)
            TextField("Remote file name", text: $uploadFilename)
            if let session = review.codex_session_id {
                Toggle("Notify original Codex session", isOn: $notifyOriginalSession)
                if notifyOriginalSession {
                    Text(session).font(.caption).foregroundStyle(.secondary).textSelection(.enabled)
                    HStack {
                        Text("Message").font(.subheadline)
                        Spacer()
                        Button("Restore Default") { editedNotification = nil }
                            .disabled(editedNotification == nil)
                    }
                    TextEditor(text: Binding(
                        get: { notificationText(review) },
                        set: { editedNotification = $0 }
                    ))
                    .frame(height: 148)
                    .border(Color.secondary.opacity(0.3))
                }
            }
            HStack {
                Spacer()
                Button("Cancel") {
                    uploadReview = nil
                    submit(["kind": .string("cancel_upload"), "id": .string(review.id)]) { _ in }
                }
                .keyboardShortcut(.cancelAction)
                Button(notifyOriginalSession ? "Upload and Notify" : "Upload") { commitUpload(review) }
                    .keyboardShortcut(.defaultAction)
                    .disabled(uploadFilename.isEmpty || (notifyOriginalSession && notificationText(review).trimmingCharacters(in: .whitespacesAndNewlines).isEmpty))
            }
        }
        .padding(18)
        .frame(minWidth: 390)
    }

    private func commitUpload(_ review: UploadReview) {
        uploadReview = nil
        var action: [String: PolarTmuxJSONValue] = [
            "kind": .string("confirm_upload"), "wait": .bool(true), "id": .string(review.id), "filename": .string(uploadFilename),
        ]
        if notifyOriginalSession { action["notification"] = .string(notificationText(review)) }
        submit(action, transfer: review.id) { reply in
            if let upload = reply.upload {
                if history { updateUpload(upload) }
                message = upload.detail
            }
        }
    }

    private func refreshUpload(_ upload: UploadStatus) {
        submit(["kind": .string("upload_status"), "id": .string(upload.id)]) { reply in
            if let result = reply.upload { updateUpload(result) }
        }
    }

    private func retryNotification(_ upload: UploadStatus) {
        var action: [String: PolarTmuxJSONValue] = [
            "kind": .string("retry_upload_notification"), "id": .string(upload.id),
        ]
        if let rejected = upload.rejected_intent { action["rejected_intent"] = .string(rejected) }
        submit(action) { reply in
            if let result = reply.upload { updateUpload(result) }
        }
    }

    private func updateUpload(_ upload: UploadStatus) {
        if let index = rows.firstIndex(where: { $0.upload?.id == upload.id }) {
            rows[index] = Row(upload, date: rows[index].date)
        } else {
            refresh()
        }
        message = upload.detail
    }

    private struct UploadReview: Decodable, Identifiable {
        let id: String
        let directory: Location
        let filename: String
        let codex_session_id: String?
        let notification_text: String?
        let notification_prefix: String?
    }

    private struct UploadStatus: Decodable {
        let id: String
        let phase: String
        let notification: String?
        let rejected_intent: String?
        let message: String?
        let destination: Location

        var canRetryNotification: Bool {
            notification == "pending" || notification == "unknown" || rejected_intent != nil
        }
        var detail: String {
            switch phase {
            case "uploading": return "Uploading… Refresh history to check its status."
            case "published":
                switch notification {
                case "accepted": return "Uploaded · Codex notified"
                case "rejected": return "Uploaded · notification rejected"
                case "unknown": return "Uploaded · notification outcome unknown"
                case "pending": return "Uploaded · notification pending"
                default: return "Uploaded"
                }
            default: return message ?? "Upload outcome unknown"
            }
        }
    }

    private struct Host: Decodable, Identifiable {
        let id: String
        let name: String
    }
    private struct Location: Decodable {
        var target_id: String
        var path: String

        var wire: PolarTmuxJSONValue { .object(["target_id": .string(target_id), "path": .string(path)]) }
    }
    private struct HistoryCursor: Decodable {
        let created_unix_ms: Double
        let download_id: String
        let upload: Bool?
        var date: Date { Date(timeIntervalSince1970: created_unix_ms / 1000) }

        var wire: PolarTmuxJSONValue { .object(["created_unix_ms": .number(created_unix_ms), "download_id": .string(download_id), "upload": .bool(upload ?? false)]) }
    }
    private struct SortOption: Decodable, Identifiable {
        let id: String
        let label: String
    }
    private struct Entry: Decodable {
        let modified_unix_seconds: TimeInterval?
        let name: String
        let kind: String
        let size: Int64?
    }
    private struct Download: Decodable {
        let cursor: HistoryCursor
        let source: Location
        let local_path: String
        let size_bytes: Int64
    }
    private struct Reply: Decodable {
        let hosts: [Host]?
        let orders: [SortOption]?
        let selected_path: String?
        let notice: String?
        let recent: Location?
        let entries: [Entry]?
        let snapshot: String?
        let trail: PolarTmuxJSONValue?
        let query: String?
        let can_back: Bool?
        let can_forward: Bool?
        let more: Bool?
        let location: Location?
        let download_directory: String?
        let custom_directory: Bool?
        let downloads: [Download]?
        let download: Download?
        let order: [HistoryCursor]?
        let next: HistoryCursor?
        let review: UploadReview?
        let upload: UploadStatus?
        let uploads: [UploadStatus]?
    }
    private struct Row: Identifiable {
        let id: String
        let name: String
        let kind: String
        let size: Int64?
        let source: Location
        let local: String?
        let upload: UploadStatus?

        var modified: Date?
        var date: Date?
        var icon: String {
            if upload != nil { return "arrow.up.doc" }
            if local != nil { return "arrow.down.doc" }
            return kind == "directory" ? "folder" : "doc"
        }
        var canDownload: Bool { local == nil && (kind == "file" || kind == "symlink") }
        var detail: String {
            let path = "\(source.target_id) · \(source.path)"
            if let upload { return "\(upload.detail) · \(path)" }
            if let modified { return kind.capitalized + " · " + modified.formatted(date: .numeric, time: .shortened) }
            return local == nil ? kind.capitalized : path
        }

        init(_ entry: Entry, folder: Location) {
            let path = folder.path.hasSuffix("/") ? folder.path + entry.name : folder.path + "/" + entry.name
            id = path
            name = entry.name
            kind = entry.kind
            size = entry.size
            modified = entry.modified_unix_seconds.map { Date(timeIntervalSince1970: $0) }
            source = Location(target_id: folder.target_id, path: path)
            local = nil
            upload = nil
        }

        init(_ download: Download) {
            date = download.cursor.date
            id = download.cursor.download_id
            name = (download.source.path as NSString).lastPathComponent
            kind = "file"
            size = download.size_bytes
            source = download.source
            local = download.local_path
            upload = nil
        }

        init(_ upload: UploadStatus, date: Date? = nil) {
            self.date = date
            id = "upload/" + upload.id
            name = (upload.destination.path as NSString).lastPathComponent
            kind = "upload"
            size = nil
            source = upload.destination
            local = nil
            self.upload = upload
        }
    }
}
