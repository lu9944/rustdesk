import 'dart:async';
import 'dart:convert';

import 'package:auto_size_text/auto_size_text.dart';
import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/models/platform_model.dart';

/// 首页左侧的 KVM 状态卡片：采集卡/HID 检测、agent 设备 ID、启停开关。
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

  Widget _line(
      String label, String value, Color? labelColor, Color? valueColor) {
    return Padding(
      padding: const EdgeInsets.only(bottom: 2),
      child: Row(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          SizedBox(
            width: 56,
            child: Text(label,
                style: TextStyle(fontSize: 11, color: labelColor)),
          ),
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
}