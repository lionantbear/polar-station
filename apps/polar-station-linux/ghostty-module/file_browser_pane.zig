//! Native table for the local Host's file browser service.
const std = @import("std");
const gdk = @import("gdk");
const gtk = @import("gtk");
const adw = @import("adw");
const glib = @import("glib");
const gio = @import("gio");
const gobject = @import("gobject");
const launcher = @import("native_file_launcher.zig");
const c = @import("gtk_c");
const BrowserLocation = @import("station_content.zig").BrowserLocation;

const Value = std.json.Value;
const Send = *const fn (?*anyopaque, []const u8) ?[]u8;
const Row = struct {
    host: []const u8,
    path: []const u8,
    local: []const u8,
    kind: []const u8,
    id: []const u8,
    notification: []const u8,
    rejected_intent: []const u8 = "",
    when: []const u8 = "",
};

const Review = struct {
    dialog: *adw.MessageDialog,
    id: []u8,
    filename: *gtk.Entry,
    notify: *gtk.CheckButton,
    editor: *gtk.TextView,
    details: *gtk.Box,
    reset: *gtk.Button,
    suggestion: [:0]u8,
    append_filename: bool,
    edited: bool = false,
    updating: bool = false,

    fn destroy(self: Review, allocator: std.mem.Allocator) void {
        self.dialog.as(gtk.Window).destroy();
        allocator.free(self.id);
        allocator.free(self.suggestion);
    }

    fn sync(self: *Review) void {
        const enabled = self.notify.getActive() != 0;
        self.details.as(gtk.Widget).setVisible(@intFromBool(enabled));
        self.reset.as(gtk.Widget).setSensitive(@intFromBool(self.edited));
        self.dialog.setResponseLabel("upload", if (enabled) "Upload and Notify" else "Upload");
        const name = std.mem.span(self.filename.as(gtk.Editable).getText());
        var valid = name.len != 0;
        if (enabled) {
            const buffer = self.editor.getBuffer();
            var first: gtk.TextIter = undefined;
            var end: gtk.TextIter = undefined;
            buffer.getBounds(&first, &end);
            const text = buffer.getText(&first, &end, 0);
            defer glib.free(text);
            valid = valid and std.mem.trim(u8, std.mem.span(text), " \t\r\n").len != 0;
        }
        self.dialog.setResponseEnabled("upload", @intFromBool(valid));
    }

    fn restoreDefault(self: *Review) void {
        const name = std.mem.span(self.filename.as(gtk.Editable).getText());
        self.updating = true;
        defer self.updating = false;
        const buffer = self.editor.getBuffer();
        // Hosts without the live filename binding supply a static suggestion.
        buffer.setText(self.suggestion, @intCast(self.suggestion.len));
        if (self.append_filename) {
            var end: gtk.TextIter = undefined;
            buffer.getEndIter(&end);
            buffer.insert(&end, name.ptr, @intCast(name.len));
        }
        self.edited = false;
        self.sync();
    }
};

pub const Pane = struct {
    allocator: std.mem.Allocator,
    arena: std.heap.ArenaAllocator,
    root: *gtk.Box,
    window: *gtk.Window,
    host: *gtk.ComboBoxText,
    order: *gtk.ComboBoxText,
    path: *gtk.Entry,
    history: *gtk.ToggleButton,
    folder_bar: *gtk.Box,
    folder_label: *gtk.Label,
    reset_folder: *gtk.Button,
    list: *gtk.StringList,
    selection: *gtk.SingleSelection,
    status: *gtk.Label,
    more: *gtk.Button,
    toolbar: *gtk.Box,
    table: *gtk.ColumnView,
    reveal_button: *gtk.Button,
    remote_button: *gtk.Button,
    open_button: *gtk.Button,
    open_with: *gtk.Button,
    directory: ?[]const u8 = null,
    upload_button: *gtk.Button,
    retry_button: *gtk.Button,
    save_button: *gtk.Button,
    cancel_button: *gtk.Button,
    transfer_id: ?[]u8 = null,
    cancel_request: ?[]u8 = null,
    save_only: bool = false,
    reveal_name: ?[]u8 = null,
    rows: std.ArrayList(Row) = .empty,
    send: Send,
    context: ?*anyopaque,
    request_id: ?[]u8 = null,
    snapshot: ?[]u8 = null,
    trail: ?[]u8 = null,
    listing_host: ?[:0]u8 = null,
    has_more: bool = false,
    appending: bool = false,
    back: *gtk.Button,
    forward: *gtk.Button,
    filters: *gtk.Box,
    refresh_history: *gtk.Button,
    search: *gtk.Entry,
    hidden: *gtk.ToggleButton,
    copy_dir: *gtk.Button,
    copy_remote: *gtk.Button,
    copy_local: *gtk.Button,
    history_cursor: ?[]u8 = null,
    populating: bool = false,
    chooser: ?*gtk.NativeDialog = null,
    review: ?Review = null,
    initial_host: ?[:0]u8 = null,

    pub fn create(allocator: std.mem.Allocator, window: *gtk.Window, send: Send, context: ?*anyopaque, location: ?BrowserLocation) !*Pane {
        const initial_host = if (location) |initial| try allocator.dupeSentinel(u8, initial.target_id, 0) else null;
        errdefer if (initial_host) |id| allocator.free(id);
        const initial_path = if (location) |initial| try allocator.dupeSentinel(u8, initial.path, 0) else null;
        defer if (initial_path) |value| allocator.free(value);
        const self = try allocator.create(Pane);
        const root = gtk.Box.new(.vertical, 8);
        root.as(gtk.Widget).setFocusable(1);
        const toolbar = gtk.Box.new(.horizontal, 6);
        const host = gtk.ComboBoxText.new();
        const order = gtk.ComboBoxText.new();
        order.as(gtk.Widget).setTooltipText("Sort this directory");
        order.as(gtk.Widget).setVisible(0);
        const path = gtk.Entry.new();
        path.as(gtk.Widget).setHexpand(1);
        path.as(gtk.Editable).setText(initial_path orelse "/");
        const history = gtk.ToggleButton.newWithLabel("Download History");
        const back = icon("go-previous-symbolic", "Back");
        const forward = icon("go-next-symbolic", "Forward");
        const up = icon("go-up-symbolic", "Parent directory");
        const refresh_button = icon("view-refresh-symbolic", "Refresh");
        const copy_dir = icon("edit-copy-symbolic", "Copy directory path");
        const copy_remote = icon("edit-copy-symbolic", "Copy remote path");
        const copy_local = icon("document-save-symbolic", "Copy local path");
        back.as(gtk.Widget).setSensitive(0);
        forward.as(gtk.Widget).setSensitive(0);
        toolbar.append(back.as(gtk.Widget));
        toolbar.append(forward.as(gtk.Widget));
        toolbar.append(up.as(gtk.Widget));
        toolbar.append(refresh_button.as(gtk.Widget));
        toolbar.append(host.as(gtk.Widget));
        toolbar.append(path.as(gtk.Widget));
        toolbar.append(copy_dir.as(gtk.Widget));
        root.append(toolbar.as(gtk.Widget));
        const filters = gtk.Box.new(.horizontal, 6);
        const search = gtk.Entry.new();
        search.setPlaceholderText("Search this directory");
        search.as(gtk.Widget).setHexpand(1);
        const hidden = gtk.ToggleButton.new();
        hidden.as(gtk.Button).setIconName("view-reveal-symbolic");
        hidden.as(gtk.Widget).setTooltipText("Show hidden files");
        filters.append(search.as(gtk.Widget));
        filters.append(hidden.as(gtk.Widget));
        filters.append(order.as(gtk.Widget));
        const actions = gtk.Box.new(.horizontal, 6);
        filters.as(gtk.Widget).setHexpand(1);
        actions.append(filters.as(gtk.Widget));
        actions.append(history.as(gtk.Widget));
        const refresh_history = icon("view-refresh-symbolic", "Refresh history");
        actions.append(refresh_history.as(gtk.Widget));
        actions.append(copy_remote.as(gtk.Widget));
        actions.append(copy_local.as(gtk.Widget));
        root.append(actions.as(gtk.Widget));

        const folder_bar = gtk.Box.new(.horizontal, 6);
        folder_bar.append(gtk.Label.new("Download folder").as(gtk.Widget));
        const folder_label = gtk.Label.new("—");
        folder_label.setXalign(0);
        folder_label.setEllipsize(.middle);
        folder_label.setSelectable(1);
        folder_label.as(gtk.Widget).setHexpand(1);
        const change_folder = gtk.Button.newWithLabel("Change…");
        change_folder.as(gtk.Widget).setTooltipText("Change the folder for future downloads");
        const reset_folder = gtk.Button.newWithLabel("Reset");
        reset_folder.as(gtk.Widget).setTooltipText("Restore the default download folder");
        reset_folder.as(gtk.Widget).setSensitive(0);
        folder_bar.append(folder_label.as(gtk.Widget));
        folder_bar.append(change_folder.as(gtk.Widget));
        folder_bar.append(reset_folder.as(gtk.Widget));
        root.append(folder_bar.as(gtk.Widget));

        const list = gtk.StringList.new(null);
        const selection = gtk.SingleSelection.new(list.as(gio.ListModel));
        selection.setAutoselect(0);
        selection.setCanUnselect(1);
        const table = gtk.ColumnView.new(selection.as(gtk.SelectionModel));
        inline for (.{ "Name", "Details", "Size" }, 0..) |title, index| {
            const factory = gtk.SignalListItemFactory.new();
            _ = gtk.SignalListItemFactory.signals.setup.connect(factory, ?*anyopaque, setupCell, null, .{});
            _ = gtk.SignalListItemFactory.signals.bind.connect(factory, ?*anyopaque, bindCell, @ptrFromInt(index + 1), .{});
            const column = gtk.ColumnViewColumn.new(title, factory.as(gtk.ListItemFactory));
            if (index != 2) column.setExpand(1);
            table.appendColumn(column);
        }
        const scroll = gtk.ScrolledWindow.new();
        scroll.setChild(table.as(gtk.Widget));
        scroll.as(gtk.Widget).setVexpand(1);
        root.append(scroll.as(gtk.Widget));

        const footer = gtk.Box.new(.horizontal, 6);
        const status = gtk.Label.new("Choose an SSH host");
        status.as(gtk.Widget).setHexpand(1);
        status.setXalign(0);
        status.setWrap(1);
        const more = gtk.Button.newWithLabel("Load more");
        const reveal = gtk.Button.newFromIconName("folder-open-symbolic");
        reveal.as(gtk.Widget).setTooltipText("Show in Local Folder");
        const remote = gtk.Button.newFromIconName("folder-remote-symbolic");
        remote.as(gtk.Widget).setTooltipText("Show Remote Directory");
        const open_with = gtk.Button.newWithLabel("Open With…");
        const open_button = gtk.Button.newWithLabel("Open");
        const upload = gtk.Button.newWithLabel("Upload…");
        const retry = gtk.Button.newWithLabel("Retry Notification");
        const save = gtk.Button.newWithLabel("Download To…");
        const cancel = gtk.Button.newWithLabel("Cancel Transfer");
        footer.append(status.as(gtk.Widget));
        footer.append(more.as(gtk.Widget));
        footer.append(reveal.as(gtk.Widget));
        footer.append(remote.as(gtk.Widget));
        footer.append(open_button.as(gtk.Widget));
        footer.append(open_with.as(gtk.Widget));
        footer.append(save.as(gtk.Widget));
        footer.append(upload.as(gtk.Widget));
        footer.append(cancel.as(gtk.Widget));
        footer.append(retry.as(gtk.Widget));
        root.append(footer.as(gtk.Widget));
        more.as(gtk.Widget).setVisible(0);
        self.* = .{
            .allocator = allocator,
            .arena = std.heap.ArenaAllocator.init(allocator),
            .root = root,
            .window = window,
            .host = host,
            .order = order,
            .path = path,
            .filters = filters,
            .refresh_history = refresh_history,
            .search = search,
            .hidden = hidden,
            .back = back,
            .forward = forward,
            .copy_dir = copy_dir,
            .copy_remote = copy_remote,
            .copy_local = copy_local,
            .history = history,
            .folder_bar = folder_bar,
            .folder_label = folder_label,
            .reset_folder = reset_folder,
            .list = list,
            .selection = selection,
            .status = status,
            .more = more,
            .toolbar = toolbar,
            .table = table,
            .reveal_button = reveal,
            .remote_button = remote,
            .open_button = open_button,
            .open_with = open_with,
            .upload_button = upload,
            .retry_button = retry,
            .save_button = save,
            .cancel_button = cancel,
            .send = send,
            .context = context,
            .initial_host = initial_host,
        };
        _ = gtk.ColumnView.signals.activate.connect(table, *Pane, activated, self, .{});
        _ = gtk.ComboBox.signals.changed.connect(order.as(gtk.ComboBox), *Pane, orderChanged, self, .{});
        _ = gtk.ComboBox.signals.changed.connect(host.as(gtk.ComboBox), *Pane, hostChanged, self, .{});
        const keys = gtk.EventControllerKey.new();
        keys.as(gtk.EventController).setPropagationPhase(.capture);
        _ = gtk.EventControllerKey.signals.key_pressed.connect(keys, *Pane, browserKey, self, .{});
        root.as(gtk.Widget).addController(keys.as(gtk.EventController));
        _ = gtk.Editable.signals.changed.connect(search.as(gtk.Editable), *Pane, searchChanged, self, .{});
        _ = gtk.ToggleButton.signals.toggled.connect(hidden, *Pane, hiddenChanged, self, .{});
        _ = gtk.Button.signals.clicked.connect(back, *Pane, historyStep, self, .{});
        _ = gtk.Button.signals.clicked.connect(forward, *Pane, historyStep, self, .{});
        _ = gtk.Button.signals.clicked.connect(copy_dir, *Pane, copyPath, self, .{});
        _ = gtk.Button.signals.clicked.connect(copy_remote, *Pane, copyPath, self, .{});
        _ = gtk.Button.signals.clicked.connect(copy_local, *Pane, copyPath, self, .{});
        _ = gtk.Entry.signals.activate.connect(path, *Pane, entered, self, .{});
        _ = gtk.ToggleButton.signals.toggled.connect(history, *Pane, historyChanged, self, .{});
        _ = gtk.Button.signals.clicked.connect(open_with, *Pane, openWith, self, .{});
        _ = gtk.Button.signals.clicked.connect(open_button, *Pane, openSelected, self, .{});
        _ = gtk.Button.signals.clicked.connect(reveal, *Pane, revealSelected, self, .{});
        _ = gtk.Button.signals.clicked.connect(remote, *Pane, remoteSelected, self, .{});
        _ = gtk.Button.signals.clicked.connect(more, *Pane, loadMore, self, .{});
        _ = gtk.Button.signals.clicked.connect(refresh_history, *Pane, refreshClicked, self, .{});
        _ = gtk.Button.signals.clicked.connect(refresh_button, *Pane, refreshClicked, self, .{});
        _ = gtk.Button.signals.clicked.connect(up, *Pane, upClicked, self, .{});
        _ = gtk.Button.signals.clicked.connect(upload, *Pane, uploadSelected, self, .{});
        _ = gtk.Button.signals.clicked.connect(retry, *Pane, retrySelected, self, .{});
        _ = gtk.Button.signals.clicked.connect(change_folder, *Pane, chooseFolder, self, .{});
        _ = gtk.Button.signals.clicked.connect(reset_folder, *Pane, resetFolder, self, .{});
        _ = gtk.Button.signals.clicked.connect(save, *Pane, chooseDownload, self, .{});
        _ = gtk.Button.signals.clicked.connect(cancel, *Pane, cancelTransfer, self, .{});
        _ = gobject.Object.signals.notify.connect(selection.as(gobject.Object), *Pane, selectionChanged, self, .{ .detail = "selected" });
        self.updateActions();
        return self;
    }

    fn selectionChanged(_: *gobject.Object, _: *gobject.ParamSpec, self: *Pane) callconv(.c) void {
        self.updateActions();
    }

    fn updateActions(self: *Pane) void {
        const busy = self.transfer_id != null;
        const history = self.history.getActive() != 0;
        const index = self.selection.getSelected();
        const row = if (index < self.rows.items.len) self.rows.items[index] else null;
        const local = if (row) |item| item.local.len != 0 else false;
        const file = if (row) |item| std.mem.eql(u8, item.kind, "file") or std.mem.eql(u8, item.kind, "symlink") else false;
        const retry = if (row) |item| item.rejected_intent.len > 0 or std.mem.eql(u8, item.notification, "pending") or std.mem.eql(u8, item.notification, "unknown") else false;
        self.order.as(gtk.Widget).setVisible(@intFromBool(!history and self.order.as(gtk.ComboBox).getActiveId() != null));
        self.folder_bar.as(gtk.Widget).setVisible(@intFromBool(history));
        self.folder_bar.as(gtk.Widget).setSensitive(@intFromBool(!busy and self.request_id == null));
        self.toolbar.as(gtk.Widget).setVisible(@intFromBool(!history));
        self.toolbar.as(gtk.Widget).setSensitive(@intFromBool(!busy));
        self.history.as(gtk.Widget).setSensitive(@intFromBool(!busy));
        self.refresh_history.as(gtk.Widget).setVisible(@intFromBool(history and !busy));
        self.filters.as(gtk.Widget).setVisible(@intFromBool(!history));
        self.filters.as(gtk.Widget).setSensitive(@intFromBool(!busy and self.snapshot != null));
        self.copy_dir.as(gtk.Widget).setSensitive(@intFromBool(self.directory != null));
        self.copy_remote.as(gtk.Widget).setVisible(@intFromBool(row != null));
        self.copy_local.as(gtk.Widget).setVisible(@intFromBool(local));
        self.table.as(gtk.Widget).setSensitive(@intFromBool(!busy));
        self.cancel_button.as(gtk.Widget).setVisible(@intFromBool(busy));
        self.cancel_button.as(gtk.Widget).setSensitive(@intFromBool(self.cancel_request == null));
        self.more.as(gtk.Widget).setVisible(@intFromBool(!busy and (self.has_more or self.history_cursor != null)));
        self.open_button.as(gtk.Widget).setVisible(@intFromBool(!busy and row != null));
        self.open_button.setLabel(if (history and !local) "Refresh Status" else "Open");
        self.open_with.as(gtk.Widget).setVisible(@intFromBool(!busy and local));
        self.upload_button.setLabel(if (history) "Upload a Copy…" else "Upload…");
        self.upload_button.as(gtk.Widget).setSensitive(@intFromBool(self.request_id == null and (local or self.directory != null)));
        self.save_button.as(gtk.Widget).setVisible(@intFromBool(!busy and !history and file));
        self.upload_button.as(gtk.Widget).setVisible(@intFromBool(!busy and (local or !history)));
        self.reveal_button.as(gtk.Widget).setVisible(@intFromBool(!busy and local));
        self.remote_button.as(gtk.Widget).setVisible(@intFromBool(!busy and history and row != null));
        self.retry_button.as(gtk.Widget).setVisible(@intFromBool(!busy and retry));
    }

    pub fn start(self: *Pane) void {
        self.submit(.{ .kind = "hosts" });
    }

    pub fn destroy(self: *Pane) void {
        launcher.cancelBrowser(self);
        if (self.trail) |raw| self.allocator.free(raw);
        if (self.listing_host) |id| self.allocator.free(id);
        self.closeDirectory();
        if (self.reveal_name) |name| self.allocator.free(name);
        if (self.transfer_id) |id| self.allocator.free(id);
        if (self.cancel_request) |id| self.allocator.free(id);
        if (self.initial_host) |id| self.allocator.free(id);
        if (self.chooser) |chooser| {
            chooser.destroy();
            chooser.unref();
        }
        if (self.review) |review| {
            self.review = null;
            if (self.emit(.{ .kind = "cancel_upload", .id = review.id })) |id| self.allocator.free(id);
            review.destroy(self.allocator);
        }
        if (self.request_id) |id| self.allocator.free(id);
        if (self.history_cursor) |id| self.allocator.free(id);
        self.arena.deinit();
        self.allocator.destroy(self);
    }

    fn emit(self: *Pane, command: anytype) ?[]u8 {
        const bytes = std.json.Stringify.valueAlloc(self.allocator, command, .{}) catch return null;
        defer self.allocator.free(bytes);
        return self.send(self.context, bytes);
    }
    fn submit(self: *Pane, command: anytype) void {
        if (self.request_id) |id| self.allocator.free(id);
        self.request_id = self.emit(command);
        self.status.setText(if (self.request_id == null) "Host unavailable" else "Loading…");
        self.updateActions();
    }
    fn closeDirectory(self: *Pane) void {
        if (self.snapshot) |cursor| {
            if (self.emit(.{ .kind = "close_directory", .cursor = cursor })) |id| self.allocator.free(id);
            self.allocator.free(cursor);
            self.snapshot = null;
        }
    }
    fn setText(self: *Pane, text: []const u8) void {
        const z = self.allocator.dupeSentinel(u8, text, 0) catch return;
        defer self.allocator.free(z);
        self.status.setText(z);
    }
    fn clearRows(self: *Pane) void {
        const empty = [_:null]?[*:0]const u8{};
        self.list.splice(0, self.list.as(gio.ListModel).getNItems(), @ptrCast(&empty));
        self.directory = null;
        self.rows = .empty;
        _ = self.arena.reset(.retain_capacity);
    }
    fn refresh(self: *Pane) void {
        if (self.transfer_id != null) return;
        defer self.updateActions();
        if (self.history_cursor) |id| self.allocator.free(id);
        self.history_cursor = null;
        if (self.history.getActive() != 0) {
            self.clearRows();
            self.closeDirectory();
            self.has_more = false;
            self.submit(.{ .kind = "history" });
        } else {
            self.browse(if (self.reveal_name != null or self.trail == null) "visit" else "refresh");
        }
    }
    fn browse(self: *Pane, action: []const u8) void {
        if (self.transfer_id != null or self.history.getActive() != 0) return;
        const host = self.host.as(gtk.ComboBox).getActiveId() orelse return;
        const order = self.order.as(gtk.ComboBox).getActiveId() orelse return;
        const visit = std.mem.eql(u8, action, "visit");
        const path = std.mem.span(self.path.as(gtk.Editable).getText());
        const index = self.selection.getSelected();
        const name = if (index < self.rows.items.len) std.fs.path.basenamePosix(self.rows.items[index].path) else null;
        const trail = std.json.parseFromSlice(Value, self.allocator, self.trail orelse
            "{\"current\":null,\"back\":[],\"forward\":[]}", .{}) catch return;
        defer trail.deinit();
        self.appending = std.mem.eql(u8, action, "more");
        self.submit(.{
            .kind = "browse",
            .action = action,
            .location = .{ .target_id = std.mem.span(host), .path = if (visit) path else self.directory orelse path },
            .query = std.mem.span(self.search.as(gtk.Editable).getText()),
            .hidden = self.hidden.getActive() != 0,
            .order = std.mem.span(order),
            .trail = trail.value,
            .selection = name,
            .reveal = self.reveal_name,
            .snapshot = self.snapshot,
            .offset = if (self.appending) self.rows.items.len else 0,
        });
        if (self.reveal_name) |value| self.allocator.free(value);
        self.reveal_name = null;
    }
    fn restoreLocation(self: *Pane) void {
        const dir = self.directory orelse return;
        const value = self.allocator.dupeSentinel(u8, dir, 0) catch return;
        defer self.allocator.free(value);
        self.populating = true;
        defer self.populating = false;
        if (self.listing_host) |host| _ = self.host.as(gtk.ComboBox).setActiveId(host);
        self.path.as(gtk.Editable).setText(value);
    }
    pub fn accept(self: *Pane, id: []const u8, envelope: Value) bool {
        if (self.cancel_request) |cancel| {
            if (std.mem.eql(u8, cancel, id)) {
                self.allocator.free(cancel);
                self.cancel_request = null;
                const message = str(field(field(envelope, "result"), "error"), "message");
                if (message.len != 0) self.setText(message) else self.status.setText("Cancelling…");
                self.updateActions();
                return true;
            }
        }
        const pending = self.request_id orelse return false;
        defer self.updateActions();
        if (!std.mem.eql(u8, pending, id)) return false;
        if (self.transfer_id) |token| {
            self.allocator.free(token);
            self.transfer_id = null;
            if (self.cancel_request) |cancel| self.allocator.free(cancel);
            self.cancel_request = null;
        }
        self.allocator.free(pending);
        self.request_id = null;
        const result = field(envelope, "result");
        if (std.mem.eql(u8, str(result, "type"), "error")) {
            self.restoreLocation();
            self.setText(str(field(result, "error"), "message"));
            return true;
        }
        const payload = field(result, "result");
        self.render(payload) catch self.status.setText("Could not display the response.");
        return true;
    }
    fn render(self: *Pane, payload: Value) !void {
        const kind = str(payload, "kind");
        if (std.mem.eql(u8, kind, "history") or std.mem.eql(u8, kind, "download_directory")) {
            const path = try self.allocator.dupeSentinel(u8, str(payload, "download_directory"), 0);
            defer self.allocator.free(path);
            self.folder_label.setText(path);
            self.folder_label.as(gtk.Widget).setTooltipText(path);
            self.reset_folder.as(gtk.Widget).setSensitive(@intFromBool(flag(payload, "custom_directory")));
            if (std.mem.eql(u8, kind, "download_directory")) {
                self.status.setText("Download folder updated");
                return;
            }
        }
        if (std.mem.eql(u8, kind, "hosts")) {
            const rows = field(payload, "hosts");
            if (rows != .array) return;
            self.populating = true;
            defer self.populating = false;
            const orders = field(payload, "orders");
            if (orders == .array and self.order.as(gtk.ComboBox).getActiveId() == null) {
                for (orders.array.items) |option| {
                    const id = try self.allocator.dupeSentinel(u8, str(option, "id"), 0);
                    defer self.allocator.free(id);
                    const title = try self.allocator.dupeSentinel(u8, str(option, "label"), 0);
                    defer self.allocator.free(title);
                    self.order.append(id, title);
                }
                self.order.as(gtk.ComboBox).setActive(0);
            }
            self.host.removeAll();
            for (rows.array.items) |row| {
                const title = try self.allocator.dupeSentinel(u8, str(row, "name"), 0);
                defer self.allocator.free(title);
                const id = try self.allocator.dupeSentinel(u8, str(row, "id"), 0);
                defer self.allocator.free(id);
                self.host.append(id, title);
            }
            if (self.initial_host) |host| {
                const found = self.host.as(gtk.ComboBox).setActiveId(host) != 0;
                self.allocator.free(host);
                self.initial_host = null;
                if (found) {
                    self.refresh();
                    return;
                }
            }
            const recent = field(payload, "recent");
            if (recent == .object) {
                const host = try self.allocator.dupeSentinel(u8, str(recent, "target_id"), 0);
                defer self.allocator.free(host);
                if (self.host.as(gtk.ComboBox).setActiveId(host) != 0) {
                    self.navigate(str(recent, "path"));
                    return;
                }
            }
            self.status.setText("Choose an SSH host");
        } else if (std.mem.eql(u8, kind, "listing")) {
            const folder = field(payload, "location");
            if (!self.appending) self.clearRows();
            const next = try std.json.Stringify.valueAlloc(self.allocator, field(payload, "trail"), .{});
            if (self.trail) |old| self.allocator.free(old);
            self.trail = next;
            const host = try self.allocator.dupeSentinel(u8, str(folder, "target_id"), 0);
            if (self.listing_host) |old| self.allocator.free(old);
            self.listing_host = host;
            const token = str(payload, "snapshot");
            if (self.snapshot) |old| {
                if (!std.mem.eql(u8, old, token)) self.closeDirectory();
            }
            if (self.snapshot == null) self.snapshot = try self.allocator.dupe(u8, token);
            self.has_more = flag(payload, "more");
            self.back.as(gtk.Widget).setSensitive(@intFromBool(flag(payload, "can_back")));
            self.forward.as(gtk.Widget).setSensitive(@intFromBool(flag(payload, "can_forward")));
            const query = str(payload, "query");
            if (!std.mem.eql(u8, query, std.mem.span(self.search.as(gtk.Editable).getText()))) {
                const text = try self.allocator.dupeSentinel(u8, query, 0);
                defer self.allocator.free(text);
                self.populating = true;
                self.search.as(gtk.Editable).setText(text);
                self.populating = false;
            }
            if (self.directory == null) self.directory = try self.arena.allocator().dupe(u8, str(folder, "path"));
            const rows = field(payload, "entries");
            if (rows != .array) return;
            for (rows.array.items) |row| {
                const path = try std.fmt.allocPrint(self.arena.allocator(), "{s}/{s}", .{
                    std.mem.trimEnd(u8, str(folder, "path"), "/"), str(row, "name"),
                });
                const stamp = field(row, "modified_unix_seconds");
                const detail = if (stamp == .integer)
                    try std.fmt.allocPrint(self.arena.allocator(), "{s} · {s}", .{ str(row, "kind"), try self.formatTime(stamp.integer) })
                else
                    str(row, "kind");
                try self.addRow(.{
                    .host = str(folder, "target_id"),
                    .path = path,
                    .local = "",
                    .kind = str(row, "kind"),
                    .id = "",
                    .notification = "",
                }, str(row, "name"), detail, field(row, "size"));
            }
            self.restoreLocation();
            self.setText(str(payload, "notice"));
            const selected = str(payload, "selected_path");
            if (selected.len != 0 and !self.appending) {
                for (self.rows.items, 0..) |row, i| {
                    if (!std.mem.eql(u8, row.path, selected)) continue;
                    self.selection.setSelected(@intCast(i));
                    self.table.scrollTo(@intCast(i), null, .flags_select, null);
                    break;
                }
            }
        } else if (std.mem.eql(u8, kind, "history")) {
            const rows = field(payload, "downloads");
            const uploads = field(payload, "uploads");
            const order = field(payload, "order");
            if (rows != .array or uploads != .array) return error.InvalidHistory;
            if (order == .array and order.array.items.len > 0) {
                var up: usize = 0;
                var down: usize = 0;
                for (order.array.items) |cursor| {
                    const kind_flag = field(cursor, "upload");
                    const is_upload = kind_flag == .bool and kind_flag.bool;
                    const entries = if (is_upload) uploads.array.items else rows.array.items;
                    const index = if (is_upload) &up else &down;
                    if (index.* >= entries.len) return error.InvalidHistory;
                    try self.addTransfer(entries[index.*], cursor, is_upload);
                    index.* += 1;
                }
            } else {
                for (uploads.array.items) |row| try self.addTransfer(row, .null, true);
                for (rows.array.items) |row| try self.addTransfer(row, field(row, "cursor"), false);
            }
            if (self.history_cursor) |old| self.allocator.free(old);
            const next = field(payload, "next");
            self.history_cursor = if (next == .object) try std.json.Stringify.valueAlloc(self.allocator, next, .{}) else null;
            self.more.as(gtk.Widget).setVisible(@intFromBool(self.history_cursor != null));
            self.status.setText(if (self.rows.items.len == 0) "No transfers" else "");
        } else if (std.mem.eql(u8, kind, "downloaded")) {
            if (!self.save_only) self.launch(str(field(payload, "download"), "local_path"), false);
            self.status.setText("Downloaded");
        } else if (std.mem.eql(u8, kind, "upload_review")) {
            try self.showUploadReview(field(payload, "review"));
            self.status.setText("");
        } else if (std.mem.eql(u8, kind, "upload_status")) {
            const upload = field(payload, "upload");
            const detail = uploadDetail(upload);
            self.setText(detail);
            // Update the displayed attempt without rebuilding the history table.
            for (self.rows.items, 0..) |*row, index| {
                if (!std.mem.eql(u8, row.kind, "upload") or !std.mem.eql(u8, row.id, str(upload, "id"))) continue;
                const notification = str(upload, "notification");
                const rejected = str(upload, "rejected_intent");
                if (!std.mem.eql(u8, notification, row.notification)) row.notification = try self.arena.allocator().dupe(u8, notification);
                if (!std.mem.eql(u8, rejected, row.rejected_intent)) row.rejected_intent = try self.arena.allocator().dupe(u8, rejected);
                const label = try std.fmt.allocPrintSentinel(self.allocator, "{s}\t{s} · {s} · {s} · {s}\t", .{ std.fs.path.basename(row.path), detail, row.when, row.host, row.path }, 0);
                defer self.allocator.free(label);
                const additions = [_:null]?[*:0]const u8{label.ptr};
                const position: c_uint = @intCast(index);
                const selected = self.selection.getSelected() == position;
                self.list.splice(position, 1, @ptrCast(&additions));
                if (selected) self.selection.setSelected(position);
                return;
            }
            if (self.history.getActive() != 0) self.refresh();
        } else if (std.mem.eql(u8, kind, "closed")) {
            self.status.setText("");
        }
    }
    fn formatTime(self: *Pane, seconds: i64) ![]const u8 {
        const date = c.g_date_time_new_from_unix_local(seconds) orelse return "";
        defer c.g_date_time_unref(date);
        const formatted = c.g_date_time_format(date, "%Y-%m-%d %H:%M") orelse return "";
        defer c.g_free(formatted);
        return self.arena.allocator().dupe(u8, std.mem.span(formatted));
    }
    fn addTransfer(self: *Pane, item: Value, cursor: Value, upload: bool) !void {
        const source = field(item, if (upload) "destination" else "source");
        const stamp = field(cursor, "created_unix_ms");
        const a = self.arena.allocator();
        const when = if (stamp == .integer) try self.formatTime(@divFloor(stamp.integer, 1000)) else "";
        const row = Row{
            .host = str(source, "target_id"),
            .path = str(source, "path"),
            .local = str(item, "local_path"),
            .kind = if (upload) "upload" else "file",
            .id = if (upload) str(item, "id") else str(cursor, "download_id"),
            .notification = str(item, "notification"),
            .rejected_intent = str(item, "rejected_intent"),
            .when = when,
        };
        const detail = try std.fmt.allocPrint(a, "{s} · {s} · {s} · {s}", .{ if (upload) uploadDetail(item) else "Downloaded", when, row.host, row.path });
        try self.addRow(row, std.fs.path.basename(row.path), detail, field(item, "size_bytes"));
    }

    fn addRow(self: *Pane, row: Row, name: []const u8, detail: []const u8, size: Value) !void {
        const a = self.arena.allocator();
        try self.rows.append(a, .{
            .when = row.when,
            .host = try a.dupe(u8, row.host),
            .path = try a.dupe(u8, row.path),
            .local = try a.dupe(u8, row.local),
            .kind = try a.dupe(u8, row.kind),
            .id = try a.dupe(u8, row.id),
            .notification = try a.dupe(u8, row.notification),
            .rejected_intent = try a.dupe(u8, row.rejected_intent),
        });
        const human_size = if (size == .integer) try std.fmt.allocPrint(a, "{d} B", .{size.integer}) else "";
        const string = try std.fmt.allocPrintSentinel(self.allocator, "{s}\t{s}\t{s}", .{ name, detail, human_size }, 0);
        defer self.allocator.free(string);
        self.list.append(string);
    }
    fn setupCell(_: *gtk.SignalListItemFactory, object: *gobject.Object, _: ?*anyopaque) callconv(.c) void {
        const item = gobject.ext.cast(gtk.ListItem, object) orelse return;
        const cell = gtk.Label.new("");
        cell.setXalign(0);
        cell.setEllipsize(.end);
        item.setChild(cell.as(gtk.Widget));
    }
    fn bindCell(_: *gtk.SignalListItemFactory, object: *gobject.Object, data: ?*anyopaque) callconv(.c) void {
        const index = @intFromPtr(data orelse return) - 1;
        const item = gobject.ext.cast(gtk.ListItem, object) orelse return;
        const value = gobject.ext.cast(gtk.StringObject, item.getItem() orelse return) orelse return;
        const widget = item.getChild() orelse return;
        const label = gobject.ext.cast(gtk.Label, widget.as(gobject.Object)) orelse return;
        var fields = std.mem.splitScalar(u8, std.mem.span(value.getString()), '\t');
        var column: usize = 0;
        while (column < index) : (column += 1) _ = fields.next();
        const text = std.heap.page_allocator.dupeSentinel(u8, fields.next() orelse "", 0) catch return;
        defer std.heap.page_allocator.free(text);
        label.setText(text);
        widget.setTooltipText(text);
    }
    fn icon(name: [:0]const u8, tooltip: [:0]const u8) *gtk.Button {
        const button = gtk.Button.newFromIconName(name);
        button.as(gtk.Widget).setTooltipText(tooltip);
        return button;
    }
    fn flag(object: Value, key: []const u8) bool {
        const value = field(object, key);
        return value == .bool and value.bool;
    }
    fn browserKey(_: *gtk.EventControllerKey, key: c_uint, _: c_uint, mods: gdk.ModifierType, self: *Pane) callconv(.c) c_int {
        if (self.history.getActive() != 0 or self.transfer_id != null) return 0;
        const search = self.search.as(gtk.Widget);
        if (key == gdk.KEY_f and mods.control_mask and !mods.shift_mask and !mods.alt_mask and !mods.super_mask) {
            _ = search.grabFocus();
            return 1;
        }
        if (key != gdk.KEY_Escape) return 0;
        const focus = self.window.getFocus() orelse return 0;
        if (focus != search and focus.isAncestor(search) == 0) return 0;
        self.search.as(gtk.Editable).setText("");
        _ = self.table.as(gtk.Widget).grabFocus();
        return 1;
    }
    fn historyStep(button: *gtk.Button, self: *Pane) callconv(.c) void {
        self.browse(if (button == self.back) "back" else "forward");
    }
    fn searchChanged(_: *gtk.Editable, self: *Pane) callconv(.c) void {
        if (!self.populating) self.browse("filter");
    }
    fn hiddenChanged(_: *gtk.ToggleButton, self: *Pane) callconv(.c) void {
        self.browse("filter");
    }
    fn copyPath(button: *gtk.Button, self: *Pane) callconv(.c) void {
        const index = self.selection.getSelected();
        const path = if (button == self.copy_dir) self.directory orelse return else blk: {
            if (index >= self.rows.items.len) return;
            const row = self.rows.items[index];
            break :blk if (button == self.copy_local) row.local else row.path;
        };
        const text = self.allocator.dupeSentinel(u8, path, 0) catch return;
        defer self.allocator.free(text);
        button.as(gtk.Widget).getClipboard().setText(text);
        self.status.setText("Path copied");
    }
    fn hostChanged(_: *gtk.ComboBox, self: *Pane) callconv(.c) void {
        if (!self.populating) self.navigate("/");
    }
    fn entered(_: *gtk.Entry, self: *Pane) callconv(.c) void {
        self.browse("visit");
    }
    fn orderChanged(_: *gtk.ComboBox, self: *Pane) callconv(.c) void {
        if (!self.populating and self.history.getActive() == 0) self.browse("filter");
    }
    fn historyChanged(_: *gtk.ToggleButton, self: *Pane) callconv(.c) void {
        if (self.history.getActive() == 0) self.clearRows();
        self.refresh();
    }
    fn refreshClicked(_: *gtk.Button, self: *Pane) callconv(.c) void {
        self.refresh();
    }
    fn upClicked(_: *gtk.Button, self: *Pane) callconv(.c) void {
        self.navigate(std.fs.path.dirnamePosix(std.mem.span(self.path.as(gtk.Editable).getText())) orelse "/");
    }
    fn openWith(_: *gtk.Button, self: *Pane) callconv(.c) void {
        const index = self.selection.getSelected();
        if (index < self.rows.items.len) self.launchCopy(self.rows.items[index].local, false, true);
    }
    fn openSelected(_: *gtk.Button, self: *Pane) callconv(.c) void {
        self.open(self.selection.getSelected());
    }
    fn revealSelected(_: *gtk.Button, self: *Pane) callconv(.c) void {
        const index = self.selection.getSelected();
        if (index < self.rows.items.len) self.launch(self.rows.items[index].local, true);
    }
    fn remoteSelected(_: *gtk.Button, self: *Pane) callconv(.c) void {
        const index = self.selection.getSelected();
        if (index >= self.rows.items.len or self.history.getActive() == 0) return;
        const row = self.rows.items[index];
        const host = self.allocator.dupeSentinel(u8, row.host, 0) catch return;
        defer self.allocator.free(host);
        const dir = self.allocator.dupeSentinel(u8, std.fs.path.dirnamePosix(row.path) orelse "/", 0) catch return;
        defer self.allocator.free(dir);
        self.populating = true;
        if (self.host.as(gtk.ComboBox).setActiveId(host) == 0) {
            self.populating = false;
            self.status.setText("The original host is unavailable.");
            return;
        }
        self.path.as(gtk.Editable).setText(dir);
        self.populating = false;
        self.reveal_name = self.allocator.dupe(u8, std.fs.path.basenamePosix(row.path)) catch return;
        self.history.setActive(0);
    }
    fn activated(_: *gtk.ColumnView, index: c_uint, self: *Pane) callconv(.c) void {
        self.open(index);
    }
    fn navigate(self: *Pane, path: []const u8) void {
        const value = self.allocator.dupeSentinel(u8, path, 0) catch return;
        defer self.allocator.free(value);
        self.path.as(gtk.Editable).setText(value);
        self.browse("visit");
    }
    fn open(self: *Pane, index: usize) void {
        if (index >= self.rows.items.len) return;
        const row = self.rows.items[index];
        if (std.mem.eql(u8, row.kind, "upload")) {
            self.submit(.{ .kind = "upload_status", .id = row.id });
        } else if (row.local.len != 0) self.launch(row.local, false) else if (std.mem.eql(u8, row.kind, "directory")) {
            self.navigate(row.path);
        } else if (!std.mem.eql(u8, row.kind, "other")) {
            self.download(row, null);
        }
    }
    fn resetFolder(_: *gtk.Button, self: *Pane) callconv(.c) void {
        self.submit(.{ .kind = "reset_download_directory" });
    }

    fn chooseFolder(_: *gtk.Button, self: *Pane) callconv(.c) void {
        if (self.chooser != null or self.request_id != null) return;
        const picker = gtk.FileChooserNative.new("Download Folder", self.window, .select_folder, "Choose Folder", "Cancel");
        self.chooser = picker.as(gtk.NativeDialog);
        self.chooser.?.setModal(1);
        _ = gtk.NativeDialog.signals.response.connect(self.chooser.?, *Pane, folderChosen, self, .{});
        self.chooser.?.show();
    }

    fn folderChosen(dialog: *gtk.NativeDialog, response: c_int, self: *Pane) callconv(.c) void {
        self.chooser = null;
        defer {
            dialog.destroy();
            dialog.unref();
        }
        if (response != @backingInt(gtk.ResponseType.accept)) return;
        const chooser = gobject.ext.cast(gtk.FileChooser, dialog) orelse return;
        const file = chooser.getFile() orelse return;
        defer file.unref();
        const path = file.getPath() orelse return self.status.setText("Choose a local folder.");
        defer glib.free(path);
        self.submit(.{ .kind = "set_download_directory", .path = std.mem.span(path) });
    }

    fn chooseDownload(_: *gtk.Button, self: *Pane) callconv(.c) void {
        const index = self.selection.getSelected();
        if (index >= self.rows.items.len or self.chooser != null or self.request_id != null) return;
        const name = self.allocator.dupeSentinel(u8, std.fs.path.basenamePosix(self.rows.items[index].path), 0) catch return;
        defer self.allocator.free(name);
        const chooser = gtk.FileChooserNative.new("Download to a New File", self.window, .save, "Download", "Cancel");
        chooser.as(gtk.FileChooser).setCurrentName(name);
        self.chooser = chooser.as(gtk.NativeDialog);
        self.chooser.?.setModal(1);
        _ = gtk.NativeDialog.signals.response.connect(self.chooser.?, *Pane, downloadChosen, self, .{});
        self.chooser.?.show();
    }

    fn downloadChosen(dialog: *gtk.NativeDialog, response: c_int, self: *Pane) callconv(.c) void {
        self.chooser = null;
        defer {
            dialog.destroy();
            dialog.unref();
        }
        const index = self.selection.getSelected();
        if (response != @backingInt(gtk.ResponseType.accept) or index >= self.rows.items.len) return;
        const chooser = gobject.ext.cast(gtk.FileChooser, dialog) orelse return;
        const file = chooser.getFile() orelse return;
        defer file.unref();
        const path = file.getPath() orelse return;
        defer glib.free(path);
        self.download(self.rows.items[index], std.mem.span(path));
    }

    fn download(self: *Pane, row: Row, path: ?[]const u8) void {
        const id = glib.uuidStringRandom();
        defer glib.free(id);
        self.startTransfer(std.mem.span(id), path != null, .{
            .kind = "download",
            .transfer_id = std.mem.span(id),
            .save_to = path,
            .location = .{ .target_id = row.host, .path = row.path },
        });
    }

    fn startTransfer(self: *Pane, id: []const u8, save_only: bool, command: anytype) void {
        if (self.transfer_id != null) return;
        const token = self.allocator.dupe(u8, id) catch return;
        self.submit(command);
        if (self.request_id == null) {
            self.allocator.free(token);
            return;
        }
        self.transfer_id = token;
        self.save_only = save_only;
        self.status.setText("Transferring…");
        self.updateActions();
    }

    fn cancelTransfer(_: *gtk.Button, self: *Pane) callconv(.c) void {
        const token = self.transfer_id orelse return;
        if (self.cancel_request != null) return;
        self.cancel_request = self.emit(.{ .kind = "cancel_transfer", .id = token });
        if (self.cancel_request == null) self.status.setText("Host unavailable");
        self.updateActions();
    }

    fn launch(self: *Pane, path: []const u8, reveal: bool) void {
        if (path.len == 0) return;
        self.launchCopy(path, reveal, false);
    }
    fn launchCopy(self: *Pane, path: []const u8, reveal: bool, ask: bool) void {
        launcher.launch(.browser, self.window, path, reveal, ask, path, self, launchCompleted) catch self.status.setText("Could not open the downloaded copy.");
    }
    fn launchCompleted(context: ?*anyopaque, path: []const u8, message: ?[]const u8, cancelled: bool) void {
        if (cancelled) return;
        const self: *Pane = @ptrCast(@alignCast(context orelse return));
        if (message) |reason| {
            const text = std.fmt.allocPrint(self.allocator, "{s} · {s}", .{ reason, path }) catch return;
            defer self.allocator.free(text);
            self.setText(text);
        }
    }
    fn uploadSelected(_: *gtk.Button, self: *Pane) callconv(.c) void {
        if (self.chooser != null or self.review != null) return;
        if (self.history.getActive() != 0) {
            const index = self.selection.getSelected();
            if (index < self.rows.items.len and self.rows.items[index].local.len > 0) {
                self.submit(.{ .kind = "prepare_upload", .download_id = self.rows.items[index].id });
            }
            return;
        }
        if (self.host.as(gtk.ComboBox).getActiveId() == null) return;
        const chooser = gtk.FileChooserNative.new("Choose File to Upload", self.window, .open, "Choose", "Cancel");
        self.chooser = chooser.as(gtk.NativeDialog);
        _ = gtk.NativeDialog.signals.response.connect(self.chooser.?, *Pane, uploadFileChosen, self, .{});
        self.chooser.?.show();
    }

    fn uploadFileChosen(dialog: *gtk.NativeDialog, response: c_int, self: *Pane) callconv(.c) void {
        self.chooser = null;
        defer {
            dialog.destroy();
            dialog.unref();
        }
        if (response != @backingInt(gtk.ResponseType.accept)) return;
        const chooser = gobject.ext.cast(gtk.FileChooser, dialog) orelse return;
        const file = chooser.getFile() orelse return;
        defer file.unref();
        const path = file.getPath() orelse return;
        defer glib.free(path);
        const host = self.listing_host orelse return;
        self.submit(.{ .kind = "prepare_local_upload", .path = std.mem.span(path), .directory = .{
            .target_id = host,
            .path = self.directory orelse return,
        } });
    }

    fn showUploadReview(self: *Pane, payload: Value) !void {
        if (self.review != null) return;
        const id = try self.allocator.dupe(u8, str(payload, "id"));
        errdefer self.allocator.free(id);
        const directory = field(payload, "directory");
        const destination = try std.fmt.allocPrintSentinel(self.allocator, "{s} · {s}", .{
            str(directory, "target_id"), str(directory, "path"),
        }, 0);
        defer self.allocator.free(destination);
        const name = try self.allocator.dupeSentinel(u8, str(payload, "filename"), 0);
        defer self.allocator.free(name);
        const prefix = str(payload, "notification_prefix");
        const suggestion = try self.allocator.dupeSentinel(u8, if (prefix.len != 0) prefix else str(payload, "notification_text"), 0);
        errdefer self.allocator.free(suggestion);
        const caption = try self.allocator.dupeSentinel(u8, str(payload, "codex_session_id"), 0);
        defer self.allocator.free(caption);
        const box = gtk.Box.new(.vertical, 8);
        const filename = gtk.Entry.new();
        filename.setPlaceholderText("Remote file name");
        filename.as(gtk.Editable).setText(name);
        box.append(filename.as(gtk.Widget));
        const notify = gtk.CheckButton.newWithLabel("Notify original Codex session");
        box.append(notify.as(gtk.Widget));
        notify.as(gtk.Widget).setVisible(@intFromBool(caption.len != 0));
        const details = gtk.Box.new(.vertical, 6);
        box.append(details.as(gtk.Widget));
        const label = gtk.Label.new(caption);
        label.setXalign(0);
        label.setSelectable(1);
        label.as(gtk.Widget).addCssClass("caption");
        details.append(label.as(gtk.Widget));
        const header = gtk.Box.new(.horizontal, 6);
        const title = gtk.Label.new("Message");
        title.setXalign(0);
        title.as(gtk.Widget).setHexpand(1);
        header.append(title.as(gtk.Widget));
        const reset = gtk.Button.newWithLabel("Restore Default");
        header.append(reset.as(gtk.Widget));
        details.append(header.as(gtk.Widget));
        const editor = gtk.TextView.new();
        editor.setWrapMode(.word_char);
        editor.setLeftMargin(8);
        editor.setRightMargin(8);
        editor.setTopMargin(6);
        editor.setBottomMargin(6);
        const scroll = gtk.ScrolledWindow.new();
        scroll.setMinContentHeight(162);
        scroll.setHasFrame(1);
        scroll.setChild(editor.as(gtk.Widget));
        details.append(scroll.as(gtk.Widget));
        const dialog = adw.MessageDialog.new(self.window, "Upload a Copy", destination);
        dialog.setExtraChild(box.as(gtk.Widget));
        dialog.addResponse("cancel", "Cancel");
        dialog.addResponse("upload", "Upload");
        dialog.setCloseResponse("cancel");
        dialog.setDefaultResponse("upload");
        self.review = .{
            .dialog = dialog,
            .id = id,
            .filename = filename,
            .notify = notify,
            .editor = editor,
            .details = details,
            .reset = reset,
            .suggestion = suggestion,
            .append_filename = prefix.len != 0,
        };
        self.review.?.restoreDefault();
        _ = gtk.Editable.signals.changed.connect(filename.as(gtk.Editable), *Pane, filenameChanged, self, .{});
        _ = gtk.CheckButton.signals.toggled.connect(notify, *Pane, notifyToggled, self, .{});
        _ = gtk.TextBuffer.signals.changed.connect(editor.getBuffer(), *Pane, messageChanged, self, .{});
        _ = gtk.Button.signals.clicked.connect(reset, *Pane, resetMessage, self, .{});
        _ = adw.MessageDialog.signals.response.connect(dialog, *Pane, uploadReviewResponse, self, .{});
        dialog.as(gtk.Window).present();
    }

    fn filenameChanged(_: *gtk.Editable, self: *Pane) callconv(.c) void {
        const review = if (self.review) |*r| r else return;
        if (review.edited) review.sync() else review.restoreDefault();
    }

    fn notifyToggled(_: *gtk.CheckButton, self: *Pane) callconv(.c) void {
        if (self.review) |*review| review.sync();
    }

    fn messageChanged(_: *gtk.TextBuffer, self: *Pane) callconv(.c) void {
        const review = if (self.review) |*r| r else return;
        if (review.updating) return;
        review.edited = true;
        review.sync();
    }

    fn resetMessage(_: *gtk.Button, self: *Pane) callconv(.c) void {
        if (self.review) |*review| review.restoreDefault();
    }

    fn uploadReviewResponse(dialog: *adw.MessageDialog, result: [*:0]const u8, self: *Pane) callconv(.c) void {
        const review = self.review orelse return;
        if (dialog != review.dialog) return;
        self.review = null;
        defer review.destroy(self.allocator);
        if (!std.mem.eql(u8, std.mem.span(result), "upload")) {
            self.submit(.{ .kind = "cancel_upload", .id = review.id });
            return;
        }
        const buffer = review.editor.getBuffer();
        var first: gtk.TextIter = undefined;
        var end: gtk.TextIter = undefined;
        buffer.getBounds(&first, &end);
        const text = buffer.getText(&first, &end, 0);
        defer glib.free(text);
        self.startTransfer(review.id, false, .{
            .kind = "confirm_upload",
            .wait = true,
            .id = review.id,
            .filename = std.mem.span(review.filename.as(gtk.Editable).getText()),
            .notification = if (review.notify.getActive() != 0) @as(?[]const u8, std.mem.span(text)) else null,
        });
    }

    fn retrySelected(_: *gtk.Button, self: *Pane) callconv(.c) void {
        const index = self.selection.getSelected();
        if (index >= self.rows.items.len) return;
        const row = self.rows.items[index];
        if (!std.mem.eql(u8, row.kind, "upload")) return;
        if (row.rejected_intent.len != 0) {
            self.submit(.{ .kind = "retry_upload_notification", .id = row.id, .rejected_intent = row.rejected_intent });
        } else if (std.mem.eql(u8, row.notification, "pending") or std.mem.eql(u8, row.notification, "unknown")) {
            self.submit(.{ .kind = "retry_upload_notification", .id = row.id });
        }
    }

    fn uploadDetail(upload: Value) []const u8 {
        const phase = str(upload, "phase");
        if (std.mem.eql(u8, phase, "uploading")) return "Uploading… Refresh history to check its status.";
        if (std.mem.eql(u8, phase, "published")) {
            const notification = str(upload, "notification");
            if (std.mem.eql(u8, notification, "accepted")) return "Uploaded · Codex notified";
            if (std.mem.eql(u8, notification, "rejected")) return "Uploaded · notification rejected";
            if (std.mem.eql(u8, notification, "unknown")) return "Uploaded · notification outcome unknown";
            if (std.mem.eql(u8, notification, "pending")) return "Uploaded · notification pending";
            return "Uploaded";
        }
        const message = str(upload, "message");
        return if (message.len != 0) message else "Upload outcome unknown";
    }

    fn loadMore(_: *gtk.Button, self: *Pane) callconv(.c) void {
        if (self.request_id != null) return;
        if (self.has_more) {
            self.browse("more");
        } else if (self.history_cursor) |raw| {
            const parsed = std.json.parseFromSlice(Value, self.allocator, raw, .{}) catch return;
            defer parsed.deinit();
            self.submit(.{ .kind = "history", .before = parsed.value });
        }
    }
};

pub fn field(value: Value, key: []const u8) Value {
    return if (value == .object) value.object.get(key) orelse .null else .null;
}

pub fn str(value: Value, key: []const u8) []const u8 {
    const result = field(value, key);
    return if (result == .string) result.string else "";
}
