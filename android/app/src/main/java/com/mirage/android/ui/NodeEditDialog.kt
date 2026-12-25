package com.mirage.android.ui

import android.content.Context
import android.text.Editable
import android.text.InputType
import android.text.TextWatcher
import android.view.View
import android.widget.CheckBox
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.RadioButton
import android.widget.RadioGroup
import android.widget.ScrollView
import android.widget.TextView
import androidx.appcompat.app.AlertDialog
import androidx.core.content.ContextCompat
import com.mirage.android.R
import com.mirage.android.data.model.Node

/**
 * 节点的新增 / 编辑对话框。
 *
 * 原先内联在 NodesFragment 里, 现在首页的节点选择弹层也要用同一套表单 ——
 * 两份表单迟早会走偏 (校验规则、默认 SNI、字段顺序), 所以抽出来共用。
 */
object NodeEditDialog {

    /** dp -> px。控件尺寸全部按密度换算, 不写裸像素值。 */
    private fun dp(ctx: Context, value: Int): Int =
        (value * ctx.resources.displayMetrics.density + 0.5f).toInt()

    /**
     * @param existing 传 null 表示新增
     * @param onSave   (uri, name) —— 校验通过后回调, 由调用方决定是新增还是更新
     */
    fun show(ctx: Context, existing: Node?, onSave: (uri: String, name: String) -> Unit) {
        // 内联错误行: 校验不通过时显示在勾选框下方, 弹窗保持打开 ——
        // 用户已填的内容不丢, 就地改正再提交。文案用既有字符串资源。
        val errorText = TextView(ctx).apply {
            setTextColor(ContextCompat.getColor(ctx, R.color.meow_error))
            textSize = 12f
            visibility = View.GONE
        }

        val layout = LinearLayout(ctx).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(ctx, 20), dp(ctx, 12), dp(ctx, 20), dp(ctx, 8))
        }

        fun field(hintRes: Int, value: String) = EditText(ctx).apply {
            hint = ctx.getString(hintRes)
            setText(value)
            textSize = 14f
            // 控件样式走主题里的 android:editTextStyle (MirageEditText),
            // 这里只覆盖内边距; 垂直间距由 layoutParams 给。
            setPadding(dp(ctx, 14), dp(ctx, 12), dp(ctx, 14), dp(ctx, 12))
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                LinearLayout.LayoutParams.WRAP_CONTENT,
            ).apply { topMargin = dp(ctx, 10) }
            // 用户一改输入就收起错误行, 不把旧错误带进下一次提交。
            addTextChangedListener(object : TextWatcher {
                override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) {}
                override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) {}
                override fun afterTextChanged(s: Editable?) {
                    errorText.visibility = View.GONE
                }
            })
        }

        val nameInput = field(R.string.node_name_hint, existing?.name ?: "")

        val radioLink = RadioButton(ctx).apply {
            text = ctx.getString(R.string.node_tab_paste)
            isChecked = true
            id = View.generateViewId()
        }
        val radioManual = RadioButton(ctx).apply {
            text = ctx.getString(R.string.node_tab_manual)
            id = View.generateViewId()
        }
        val radioGroup = RadioGroup(ctx).apply {
            orientation = RadioGroup.HORIZONTAL
            setPadding(0, dp(ctx, 10), 0, dp(ctx, 10))
            addView(radioLink)
            addView(radioManual)
        }

        val linkInput = field(R.string.node_hint, existing?.uri ?: "")

        val serverInput = field(R.string.node_server_hint, existing?.server ?: "")
        val portInput = field(R.string.node_port_hint, existing?.port ?: "443").apply {
            inputType = InputType.TYPE_CLASS_NUMBER
        }
        val pwdInput = field(R.string.node_password_hint, existing?.password ?: "").apply {
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD
        }
        val sniInput = field(R.string.node_sni_hint, existing?.sni ?: "www.apple.com")
        val manualBox = LinearLayout(ctx).apply {
            orientation = LinearLayout.VERTICAL
            visibility = View.GONE
            addView(serverInput)
            addView(portInput)
            addView(pwdInput)
            addView(sniInput)
        }

        // 放在 manualBox 之外: 「粘贴链接」与「手工填写」两种模式下都可见可勾选。
        val pfsCheckBox = CheckBox(ctx).apply {
            text = ctx.getString(R.string.node_pfs_checkbox)
            isChecked = existing?.pfs ?: false
        }

        // 粘贴的链接若已带 pfs 参数, 同步勾选框状态, 避免保存的 URI 与勾选框
        // 脱节 (例如粘贴 ...&pfs=1 但勾选框仍停在未勾选)。
        linkInput.addTextChangedListener(object : TextWatcher {
            override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) {}
            override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) {}
            override fun afterTextChanged(s: Editable?) {
                val text = s?.toString().orEmpty()
                if (Node.hasExplicitPfsParam(text)) {
                    pfsCheckBox.isChecked = Node(uri = text).pfs
                }
            }
        })

        radioGroup.setOnCheckedChangeListener { _, checkedId ->
            val manual = checkedId == radioManual.id
            manualBox.visibility = if (manual) View.VISIBLE else View.GONE
            linkInput.visibility = if (manual) View.GONE else View.VISIBLE
            // 切换模式时两种模式的校验规则不同, 旧错误不再适用。
            errorText.visibility = View.GONE
        }

        layout.addView(nameInput)
        layout.addView(radioGroup)
        layout.addView(linkInput)
        layout.addView(manualBox)
        layout.addView(pfsCheckBox)
        // 内联错误行放在勾选框之后、按钮区之上。
        layout.addView(
            errorText,
            LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                LinearLayout.LayoutParams.WRAP_CONTENT,
            ).apply { topMargin = dp(ctx, 10) },
        )

        // ScrollView 包裹: 小屏或横屏弹键盘时内容可能超过一屏,
        // 裸 LinearLayout 会被裁掉且无法滚动。
        val scrollView = ScrollView(ctx).apply { addView(layout) }

        val dialog = AlertDialog.Builder(ctx)
            .setTitle(if (existing == null) R.string.nodes_add else R.string.node_edit_title)
            .setView(scrollView)
            .setPositiveButton(R.string.save, null)
            .setNegativeButton(R.string.cancel, null)
            .create()
        dialog.show()

        // 覆写正按钮: 校验不通过时显示内联错误并**保持弹窗不关闭**,
        // 用户已填的内容不丢; 校验通过才保存并收起。
        dialog.getButton(AlertDialog.BUTTON_POSITIVE).setOnClickListener {
            val uri = if (radioLink.isChecked) {
                val v = linkInput.text.toString().trim()
                if (!v.startsWith("mirage://")) {
                    errorText.setText(R.string.node_uri_prefix_error)
                    errorText.visibility = View.VISIBLE
                    return@setOnClickListener
                }
                Node.withPfs(v, pfsCheckBox.isChecked)
            } else {
                val server = serverInput.text.toString().trim()
                val port = portInput.text.toString().trim().ifEmpty { "443" }
                val pwd = pwdInput.text.toString()
                val sni = sniInput.text.toString().trim().ifEmpty { "www.apple.com" }
                if (server.isEmpty() || pwd.isEmpty()) {
                    errorText.setText(R.string.node_required_fields)
                    errorText.visibility = View.VISIBLE
                    return@setOnClickListener
                }
                Node.uriOf(server, port, pwd, sni, pfs = pfsCheckBox.isChecked)
            }
            errorText.visibility = View.GONE
            onSave(uri, nameInput.text.toString().trim())
            dialog.dismiss()
        }
    }
}