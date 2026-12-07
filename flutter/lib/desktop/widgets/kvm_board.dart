import 'dart:async';
import 'dart:convert';

import 'package:auto_size_text/auto_size_text.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/models/platform_model.dart';

/// 首页左侧的 KVM 状态卡片：采集卡/HID/密码、agent 设备 ID、启停开关。
class KvmBoard extends StatefulWidget {
  const KvmBoard({super.key});

  @override
  State<KvmBoard> createState() => _KvmBoardState();
}

class _KvmBoardState extends State<KvmBoard> {
  Map<String, dynamic> _status = const {};
  bool _busy = false;
  Timer? _timer;

  @override
  void initState() {
    super.initState();
    _refresh();
    _timer = Timer.periodic(const Duration(seconds: 2), (_) => _refresh());
  }

  @override
  void dispose() {
    _timer?.cancel();
    super.dispose();
  }

  Future<void> _refresh() async {
    if (_busy) return;
    try {
      final raw = await bind.mainKvmStatus();
      final status = jsonDecode(raw) as Map<String, dynamic>;
      if (mounted) setState(() => _status = status);
    } catch (_) {}
  }

  Future<void> _toggle(bool enabled) async {
    setState(() => _busy = true);
    try {
      final raw = await bind.mainKvmSetEnabled(enabled: enabled);
      final status = jsonDecode(raw) as Map<String, dynamic>;
      if (mounted) setState(() => _status = status);
    } catch (_) {
    } finally {
      if (mounted) setState(() => _busy = false);
    }
  }

  Future<void> _refreshPassword() async {
    setState(() => _busy = true);
    try {
      final raw = await bind.mainKvmUpdateTemporaryPassword();
      final status = jsonDecode(raw) as Map<String, dynamic>;
      if (mounted) setState(() => _status = status);
      if (status['error'] != null) showToast(status['error'].toString());
    } catch (_) {
    } finally {
      if (mounted) setState(() => _busy = false);
    }
  }

  void _copyPassword(String password) {
    if (password.isEmpty) return;
    Clipboard.setData(ClipboardData(text: password));
    showToast('Copied');
  }

  Future<void> _editPassword() async {
    final controller = TextEditingController();
    final ok = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('Set KVM Password'),
        content: TextField(
          controller: controller,
          obscureText: true,
          autofocus: true,
          decoration: const InputDecoration(labelText: 'Permanent password'),
          onSubmitted: (_) => Navigator.pop(ctx, true),
        ),
        actions: [
          TextButton(
              onPressed: () => Navigator.pop(ctx, false),
              child: const Text('Cancel')),
          TextButton(
              onPressed: () => Navigator.pop(ctx, true),
              child: const Text('Save')),
        ],
      ),
    );
    final password = controller.text;
    controller.dispose();
    if (ok != true || password.isEmpty) return;
    setState(() => _busy = true);
    try {
      final raw = await bind.mainKvmSetPassword(password: password);
      final status = jsonDecode(raw) as Map<String, dynamic>;
      if (mounted) setState(() => _status = status);
      if (status['error'] != null) {
        showToast(status['error'].toString());
      } else {
        showToast('KVM password updated');
      }
    } catch (_) {
    } finally {
      if (mounted) setState(() => _busy = false);
    }
  }

  @override
  Widget build(BuildContext context) {
    if (!(_status['supported'] as bool? ?? false)) {
      return const SizedBox.shrink();
    }
    final capture =
        (_status['capture'] as Map?)?.cast<String, dynamic>() ?? const {};
    final hid = (_status['hid'] as Map?)?.cast<String, dynamic>() ?? const {};
    final config =
        (_status['config'] as Map?)?.cast<String, dynamic>() ?? const {};
    final available = _status['available'] as bool? ?? false;
    final active = _status['service_active'] as bool? ?? false;
    final hidConnected = hid['connected'] as bool? ?? false;
    final device = capture['device'] as String? ?? '';
    final name = (capture['name'] as String?)?.isNotEmpty == true
        ? capture['name'] as String
        : 'Capture card';
    final usb = capture['usb'] as bool? ?? false;
    final deviceId = _status['device_id'] as String? ?? '';
    final temporaryPassword = hid['temporary_password'] as String? ?? '';
    final permanentSet = hid['permanent_password_set'] as bool? ?? false;
    final verification = hid['verification_method'] as String? ?? '';
    final oneTimeAllowed = verification != 'use-permanent-password';
    final width = config['width'];
    final height = config['height'];
    final fps = config['fps'];
    final textColor = Theme.of(context).textTheme.titleLarge?.color;
    final muted = textColor?.withOpacity(0.55);
    final ok = available && hidConnected;
    final dotColor = active
        ? (ok ? const Color(0xFF00B42A) : const Color(0xFFFF7D00))
        : Colors.grey;
    final resolution = (width != null && height != null)
        ? '$width x $height${fps != null && '$fps' != '0' ? ' @ $fps' : ''}'
        : '';

    return Container(
      margin: const EdgeInsets.only(left: 20, right: 11, top: 10),
      padding: const EdgeInsets.fromLTRB(10, 8, 10, 6),
      decoration: BoxDecoration(
        border: Border.all(color: Theme.of(context).dividerColor, width: 0.5),
        borderRadius: const BorderRadius.all(Radius.circular(6)),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            children: [
              Container(
                width: 8,
                height: 8,
                decoration:
                    BoxDecoration(color: dotColor, shape: BoxShape.circle),
              ),
              const SizedBox(width: 6),
              Text(
                'KVM',
                style: TextStyle(
                    fontSize: 14,
                    fontWeight: FontWeight.w600,
                    color: textColor),
              ),
              const Spacer(),
              if (_busy)
                const SizedBox(
                    width: 14,
                    height: 14,
                    child: CircularProgressIndicator(strokeWidth: 2)),
            ],
          ),
          const SizedBox(height: 6),
          _line('Capture',
              available ? '$name${usb ? ' (USB)' : ' (PCIe)'}' : 'Not detected',
              muted, available ? textColor : muted),
          _line('Device', device.isNotEmpty ? device : '-', muted, textColor),
          _line(
              'HID',
              hidConnected
                  ? '${hid['model'] ?? 'CH9329'} @ ${hid['baud'] ?? '-'}'
                  : 'Not connected',
              muted,
              hidConnected ? textColor : muted),
          _line('KVM ID', deviceId.isNotEmpty ? deviceId : '-', muted, textColor),
          if (resolution.isNotEmpty) _line('Config', resolution, muted, textColor),
          _oneTimeLine(temporaryPassword, oneTimeAllowed, active && hidConnected,
              muted, textColor),
          _permanentLine(permanentSet, active && hidConnected, muted, textColor),
          Row(
            children: [
              Text('KVM Mode', style: TextStyle(fontSize: 12, color: muted)),
              const Spacer(),
              Switch(
                value: active,
                onChanged: _busy ? null : _toggle,
                materialTapTargetSize: MaterialTapTargetSize.shrinkWrap,
              ),
            ],
          ),
        ],
      ),
    );
  }

  Widget _label(String text, Color? color) {
    return SizedBox(
      width: 60,
      child: AutoSizeText(
        text,
        maxLines: 1,
        minFontSize: 8,
        maxFontSize: 11,
        style: TextStyle(color: color),
      ),
    );
  }

  Widget _line(
      String label, String value, Color? labelColor, Color? valueColor) {
    return Padding(
      padding: const EdgeInsets.only(bottom: 2),
      child: Row(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          _label(label, labelColor),
          Expanded(
            child: AutoSizeText(
              value,
              maxLines: 1,
              minFontSize: 8,
              maxFontSize: 11,
              overflow: TextOverflow.ellipsis,
              style: TextStyle(color: valueColor),
            ),
          ),
        ],
      ),
    );
  }

  Widget _oneTimeLine(String password, bool allowed, bool enabled,
      Color? labelColor, Color? valueColor) {
    final value = !allowed
        ? 'Permanent only'
        : (password.isNotEmpty ? password : '-');
    return Padding(
      padding: const EdgeInsets.only(bottom: 2),
      child: Row(
        children: [
          _label('One-time', labelColor),
          Expanded(
            child: AutoSizeText(
              value,
              maxLines: 1,
              minFontSize: 8,
              maxFontSize: 11,
              overflow: TextOverflow.ellipsis,
              style: TextStyle(color: valueColor),
            ),
          ),
          if (allowed && password.isNotEmpty)
            _icon(Icons.copy, '复制一次性密码',
                enabled ? () => _copyPassword(password) : null, labelColor),
          if (allowed)
            _icon(Icons.refresh, '刷新一次性密码',
                enabled ? _refreshPassword : null, labelColor),
        ],
      ),
    );
  }

  Widget _permanentLine(
      bool set, bool enabled, Color? labelColor, Color? valueColor) {
    return Padding(
      padding: const EdgeInsets.only(bottom: 2),
      child: Row(
        children: [
          _label('Permanent', labelColor),
          Expanded(
            child: AutoSizeText(
              enabled ? (set ? 'Set' : 'Not set') : '-',
              maxLines: 1,
              minFontSize: 8,
              maxFontSize: 11,
              overflow: TextOverflow.ellipsis,
              style: TextStyle(color: valueColor),
            ),
          ),
          _icon(Icons.edit, '设置永久密码', enabled ? _editPassword : null,
              labelColor),
        ],
      ),
    );
  }

  Widget _icon(
      IconData icon, String tip, VoidCallback? onTap, Color? color) {
    return Tooltip(
      message: tip,
      child: InkWell(
        onTap: onTap,
        child: Padding(
          padding: const EdgeInsets.only(left: 4),
          child: Icon(icon, size: 14, color: color?.withOpacity(0.7)),
        ),
      ),
    );
  }
}