# tools-blender：RAH 的 Blender 5.3+ 工具外掛

## 啟用與連線

1. 在 **RAH → Settings → Features** 開啟 **Blender**。該處可用 **Check connection** 診斷、**Capture viewport** 擷取、**Download Bridge** 下載外掛，三項都直接執行工具並套用 RAH 權限。終端機可用 `rah --with blender`，也可在 `rah.toml` 的 `features` 陣列加入 `"blender"`。
2. 要使用已開啟的 Blender 場景，請在 Blender **3D Viewport** 按 **N**，開啟 **RAH → Connect**。
3. 第一次使用若沒有 **RAH** 分頁，請在 RAH 要求助理執行 `blender.prepare_bridge {}`。核准後會回傳外掛檔案的完整路徑。在 Blender 的 **Edit → Preferences → Add-ons** 開啟右上角選單，選擇 **Install from Disk**，安裝該 `.py` 並啟用 **RAH Bridge**。從原始碼使用時，也可在 Blender 的 **Text Editor** 開啟 [scene_bridge.py](scene_bridge.py) 後按 **Run Script**，同時顯示面板並連線。
4. 在 RAH 要求助理執行 `blender.doctor {}`，核對安裝位置、連線、PID 和目前檔案。找不到安裝時，先使用 `blender.locate {}`，可攜版也可在啟動 RAH 前將 `RAH_BLENDER_EXE` 指向 `blender.exe` 的絕對路徑。

若尚未連線，第一個場景操作會自動開啟一個新的 Blender 視窗。要操作既有檔案，先在該視窗按 **Connect**。同一時間只連接一個實例。切換時，先在原視窗按 **Disconnect**，再連線到另一個視窗。關閉 RAH 功能開關會卸載工具，Blender 視窗和編輯內容會保留。

如果診斷顯示已連線但 Bridge 需要更新，可在同一個 Blender 視窗的 **Text Editor → Open** 開啟 `blender.prepare_bridge` 回傳的新檔案，按 **Run Script** 更新目前連線。這會保留開啟的場景和未儲存的編輯。用 **Check connection** 或 `blender.doctor {}` 查看目前連線的 `bridge_version`、`bridge_current` 和 `rig_tools_supported`。

**Preferences → Add-ons** 顯示的是磁碟上已安裝的版本。要讓新版在重開 Blender 後載入，先停用已安裝的 **RAH Bridge**，再用 **Install from Disk** 安裝 `blender.prepare_bridge` 產生的新檔案並啟用。如果連線中斷，回 3D Viewport 按 **N → RAH → Connect**。

Windows 完整版使用隨附的 `runtime\bin\python.exe`，精簡版使用 PATH 上的 Python 3.10 以上版本。範例設定見 [blender.toml](blender.toml)。

## 場景工具

| 工具 | 參數範例 | 用途 |
| --- | --- | --- |
| `blender.session` | `{}` | 查詢已連線視窗的版本、場景與檔案，未連線時顯示操作提示。 |
| `blender.scene_info` | `{}` | 查詢場景單位、物件和選取數、未儲存狀態與播放範圍。 |
| `blender.stage_info` | `{}` | 分頁查攝影機、燈光、目前算圖攝影機、解析度和比例。 |
| `blender.create_camera` | `{"name":"Review Camera","position":[4,-6,3],"target":[0,0,0],"lens_mm":50,"make_active":true}` | 以世界位置與目標建立透視攝影機。用 `projection:"orthographic"` 和 `ortho_scale` 建立正交攝影機。 |
| `blender.activate_camera` | `{"name":"Review Camera"}` | 將指定攝影機設為目前場景的算圖攝影機。 |
| `blender.create_light` | `{"name":"Key","kind":"area","position":[2,-3,4],"target":[0,0,0],"energy":350,"size":2}` | 建立區域燈、點光源或太陽光。區域燈與太陽光指定目標，點光源以位置照射。 |
| `blender.render_preview` | `{"file":"D:/exports/Preview.png","camera":"Review Camera","frame":12.5,"max_size":600,"samples":8}` | 以獨立 CPU Cycles 程序算出指定影格的 PNG。省略 `frame` 或 `camera` 會使用目前影格或活動攝影機。 |
| `blender.render_contact_sheet` | `{"file":"D:/exports/Poses.png","frames":[1,12,24],"columns":3}` | 以同一台攝影機算出 2–9 個指定影格，並依輸入順序拼成一張 PNG 對照圖。 |
| `blender.capture_viewport` | `{"max_size":768}` | 回傳 Blender 3D Viewport 的 PNG 圖片給 RAH 和模型，包含目前的視角與顯示模式。 |
| `blender.set_view` | `{"angle":"front","shading":"wireframe"}` | 切到指定視角及顯示模式，方便擷取正視圖、側視圖、等角視圖或線框。 |
| `blender.workflow` | `{"goal":"reference_match"}` | 取得參考圖匹配、道具製作、動畫、材質燈光或資產品質檢查的操作順序與對應工具。 |
| `blender.list` | `{"scope":"selection"}` | 列出物件名稱。用 `scene` 查整個場景。 |
| `blender.scene_objects` | `{"object_type":"MESH","limit":20}` | 分頁查詢物件名稱、類型和父物件。 |
| `blender.inspect` | `{"name":"Box"}` | 查詢世界位置、世界旋轉、局部縮放與父物件。 |
| `blender.mesh_info` | `{"name":"Box"}` | 查詢基礎網格的頂點、邊、面、三角面、UV 層和材質槽。 |
| `blender.mesh_components` | `{"name":"Box","scope":"faces","limit":20}` | 分頁查詢基礎網格的頂點、邊或面及其索引。 |
| `blender.edit_mesh` | `{"name":"Box","operation":"extrude","indices":[0],"offset_vector":[0,0,1]}` | 沿局部向量擠出面，也支援以 `width`、`segments` 倒角及將指定頂點合併到中心。 |
| `blender.create_armature` | `{"name":"Rig","bones":[{"name":"Root","head":[0,0,0],"tail":[0,0,1]}]}` | 建立骨架。子骨骼可用 `parent` 指定父骨骼。 |
| `blender.set_skin_weights` | `{"name":"Box","armature":"Rig","vertices":[{"vertex":0,"weights":[{"bone":"Root","weight":1}]}]}` | 綁定網格並更新指定頂點的變形骨骼權重。 |
| `blender.rig_info` | `{"name":"Box"}` | 查詢骨骼階層，或檢查網格綁定、未加權和未正規化的頂點。 |
| `blender.asset_preflight` | `{"name":"Box","triangle_budget":3000,"require_uv":true,"closed_surface":true}` | 檢查網格拓撲、三角面預算、UV 與材質，回傳缺陷數和範例索引。 |
| `blender.modifiers` | `{"name":"Box"}` | 依求值順序列出修改器，包含視窗與算圖啟用狀態。 |
| `blender.add_modifier` | `{"name":"Box","kind":"bevel","width":0.08,"segments":3}` | 在現有堆疊尾端新增可 Undo 的修改器。另支援 `solidify` 的 `thickness` 和 `subdivision` 的 `levels`。 |
| `blender.export_glb` | `{"objects":["Box"],"file":"D:/exports/Box.glb","triangle_budget":3000}` | 將指定網格匯出為目前影格的靜態 GLB，回傳實際三角面數及檔案大小。 |
| `blender.export_animation` | `{"objects":["Box"],"file":"D:/exports/Box-animated.glb"}` | 匯出具動畫或蒙皮的 GLB／FBX，並隨網格匯出所使用的骨架。 |
| `blender.render_sequence` | `{"directory":"D:/exports/Frames","frames":[1,12,24]}` | 依指定順序算出 PNG 序列和影格對照表。取消或失敗時不交付部分序列。 |
| `blender.uv_info` | `{"name":"Box"}` | 分頁列出基礎網格的 UV map、角點數，以及目前編輯和算圖採用的 UV map。 |
| `blender.uv_check` | `{"name":"Box","uv_map":"UVMap","tile_u":0,"tile_v":0}` | 查詢無效座標、退化面、超出指定 tile 的面與有面積的重疊。 |
| `blender.project_uv` | `{"name":"Panel","uv_map":"Planar","plane":"xy","margin":0.05}` | 建立新的平面投影 UV map。適合板件等平坦物件，可在 Blender 以一次 Undo 復原。 |
| `blender.create` | `{"shape":"cube","name":"Box"}` | 在 Object Mode 建立 cube、sphere、cylinder、plane 或 cone。 |
| `blender.select` | `{"name":"Box"}` | 以一個物件取代目前選取。 |
| `blender.move` | `{"name":"Box","x":3,"y":2,"z":0}` | 設定絕對世界位置，使用 Blender 場景單位。 |
| `blender.rotate` | `{"name":"Box","x":0,"y":0,"z":45}` | 以度數設定絕對世界 XYZ Euler 旋轉。 |
| `blender.scale` | `{"name":"Box","x":2,"y":1,"z":1}` | 設定局部 XYZ 縮放倍率。 |
| `blender.transform_batch` | `{"changes":[{"name":"Box","location":[3,2,0]},{"name":"Wheel","rotation_degrees":[0,0,45],"scale":[2,2,2]}]}` | 在一個 Undo 步驟內更新多個物件的局部變換，並回傳更新前後的值。 |
| `blender.reparent` | `{"name":"Box","parent":"Empty"}` | 重新指定父物件並保留世界變換。省略 `parent` 可解除一般物件父子關係。 |
| `blender.materials` | `{}` | 分頁列出目前檔案裡的材質。 |
| `blender.material_textures` | `{"name":"Red"}` | 查詢材質圖上的影像節點、色彩空間、打包狀態，以及遺失的影像或 UDIM。 |
| `blender.set_pbr_texture` | `{"name":"Red","channel":"normal","file":"D:/textures/Normal.png"}` | 把貼圖接到 Principled BSDF，依用途配置色彩空間。 |
| `blender.bake_texture` | `{"name":"Box","file":"D:/exports/Color.png","bake_pass":"diffuse_color","size":512}` | 從場景副本烘焙漫反射顏色、切線法線或環境光遮蔽。 |
| `blender.create_material` | `{"name":"Red","r":1,"g":0.2,"b":0}` | 以線性 RGB 建立 Principled BSDF 材質。 |
| `blender.assign_material` | `{"name":"Box","material":"Red"}` | 用單一材質取代指定網格的材質槽。共用網格時會為指定物件建立獨立副本。 |
| `blender.set_playback_range` | `{"start":1,"end":48}` | 設定播放起訖影格。 |
| `blender.set_current_frame` | `{"frame":12.5}` | 跳到指定影格，支援子影格。 |
| `blender.set_keyframe` | `{"name":"Box","channel":"location_z","frame":12,"value":5}` | 在一個局部位移、Euler 旋轉或縮放通道新增或取代關鍵影格。 |
| `blender.keyframes` | `{"name":"Box","channel":"location_z"}` | 分頁查詢物件目前 Action 與 slot 的單一通道關鍵影格。 |
| `blender.animation_info` | `{"name":"Box"}` | 查看目前 Action、slot、各通道的影格範圍，以及 NLA 軌道與 Driver 數。 |
| `blender.keyframe_batch` | `{"keys":[{"name":"Box","channel":"location_z","frame":12,"value":5,"interpolation":"linear"}]}` | 批次新增或取代最多 64 個局部變換鍵，支援一次 Undo。 |
| `blender.addon_guide` | `{}` | 取得可執行的 Python Operator 範本和離線測試步驟。 |

### 交付範圍

網格編輯使用基礎網格的 0 起算索引。每次修改後需重新查詢索引。擠出、倒角和合併保留原本的物件選取，桌面版支援 Undo。形狀鍵或 Multires 網格需要先處理相容性才能改拓撲。

蒙皮權重按頂點正規化。工具更新選定頂點的變形骨骼群組，並保留其他用途的群組。網格尚無父物件時，綁定會將其掛到骨架下並保留世界變換。已綁定另一副骨架的網格需要先處理原綁定。批次打鍵可用骨架名稱作為 `name`、骨骼名稱作為 `bone`，以同樣方式查詢該骨骼的鍵。動畫 GLB 保留輸出的活躍 Action 和蒙皮，FBX 使用 Blender 的動畫烘焙設定。

PNG 序列在暫存目錄算圖，完整後才發佈到指定的新目錄。可使用 RAH 的停止操作取消背景算圖。貼圖烘焙使用指定或活動 UV map，要求待烘焙的面已有節點材質。背景烘焙輸出 PNG，原場景的節點與材質保持原狀。

Blender 可能為同名物件或材質加上編號，後續操作請使用工具回傳的實際名稱。分頁結果包含 `items`、`total`、`offset` 和 `next_offset`。預設每頁 50 筆，`limit` 可設為 1–100。動畫通道使用 `location_x`、`rotation_y`、`scale_z` 這類名稱，旋轉鍵以度數輸入與回傳。

模型收到縮短的分頁時，`rah_page_preview` 會標明省略的筆數。若需要該頁的其餘資料，可從原 `offset` 加上已顯示的筆數繼續，以較小的 `limit` 查詢。完整結果仍可在 session 中查看。

`blender.transform_batch` 每批最多 32 個物件，使用各物件的局部座標。旋轉以物件目前的 Euler 順序及度數表示。桌面版須在 Object Mode，並啟用至少兩步的 Global Undo。整批先驗證再修改，執行中失敗會還原已修改的變換。成功後可在 Blender 按一次 **Ctrl+Z** 復原整批。

`blender.add_modifier` 在 Object Mode 將新修改器加到網格的既有堆疊。倒角預設寬度 0.1、兩段，實體化預設厚度 0.05，細分預設一級並同步設定視窗和算圖的細分級別。倒角寬度與厚度使用物件局部單位。新增後，`blender.mesh_info` 顯示基礎網格，`blender.asset_preflight` 預設顯示經修改器求值後的網格。桌面版可按一次 **Ctrl+Z** 移除本次新增的修改器。

匯出時提供目前視圖層中 1–32 個可選取的網格名稱，以及既有資料夾下的新 `.glb` 絕對路徑。工具輸出含修改器結果與材質的靜態 GLB，並保留原先的選取和作用中物件。選填的 `triangle_budget` 以實際匯出結果計算。超出預算或檔案檢查失敗時，工具會保留目的地原狀。

UV 檢查使用基礎網格，所以回傳的面索引可對照 Blender 原始網格。省略 `uv_map` 時使用目前啟用的 UV map。越界檢查預設以 `[0,1] × [0,1]` 為範圍，重疊檢查涵蓋整張 UV map。只有相交面積的不同面會被列為重疊，共用邊或角點可以貼合。重疊檢查遇到規模上限時，`overlap_status` 會指出結果未完成。

平面投影可選 `xy`、`xz` 或 `yz`，保持投影長寬比並置中於第一個 UV tile，預設保留 0.02 的邊距。既有 UV map 會保留，共用的網格會為目標物件建立獨立副本。預設將新 map 設成編輯中的活動 UV，傳入 `activate:false` 可保留原活動 map。具有多個朝向或曲面的模型，可用 `blender.uv_check` 檢查投影造成的退化或重疊。

建立攝影機時，`make_active` 預設為 `false`，可在審查時再啟用該攝影機。使用 `blender.set_view {"angle":"camera"}` 從目前的算圖攝影機觀看，再用 `blender.capture_viewport` 擷取固定構圖。擷取結果會附上視圖模式和攝影機名稱。新建攝影機與燈光不改變物件選取，都可在 Blender 按一次 **Ctrl+Z** 復原。

算圖預覽包含目前場景的材質與燈光。提供既有資料夾中新的 PNG 絕對路徑，工具會從暫存場景副本以 CPU Cycles 算圖，保留目前開啟的場景和算圖設定。預設最長邊 768 像素、8 樣本，可用 `max_size`（128–1024）和 `samples`（1–64）調整。背景預覽停用自動執行腳本、Compositor 和 Video Sequencer。背景算圖逾時或出錯時不會交付 PNG，同名檔案會保留。

動畫對照圖按輸入影格順序由左至右、由上至下排列，並回傳每個格子的影格、列數與欄數。預設 4 樣本，`max_size` 限制整張圖的最長邊，每格維持攝影機畫面的比例。對照圖固定使用指定攝影機，因此動畫時間軸上的攝影機切換標記不會中途換鏡頭。

批次打鍵會為每個目標物件建立獨立的活動 Action 副本，先處理整批關鍵影格，再切換物件的 Action。其他共用來源 Action 的物件和現有 NLA 軌道會沿用原動畫。選填的插值有 `constant`、`linear`、`bezier`。回傳包含實際儲存的影格、值和插值，可用 `blender.animation_info` 和 `blender.keyframes` 核對。桌面版按一次 **Ctrl+Z** 可回到批次前的 Action。

擷取前請讓已連線的 Blender 視窗顯示 3D Viewport，再對 RAH 說「擷取目前的 Blender 3D 視窗」。同一個視窗有多個 3D 視區時，擷取面積最大的一個。`max_size` 限制最長邊，可設為 128–1024 像素，預設 768。若已裝過舊版 RAH Bridge，請用 `blender.prepare_bridge` 取得新版外掛，重新安裝後連線。

## 參考圖與資產檢查

- 有參考圖時，可對 RAH 說「以這張參考圖做 Blender 道具，先比對構圖與輪廓，每輪修改後用同一視角擷取」。`blender.workflow` 會依 `reference_match`、`prop`、`animation` 或 `asset_review` 回傳可用的操作步驟。
- 交付前可說「檢查 Box 是否低於 3,000 個三角面，並檢查 UV 和封閉性，再擷取等角與正面線框」。`blender.set_view` 可以切換六個軸向、等角或保留當前視角。顯示模式可用 `solid`、`wireframe`、`material` 或 `rendered`。畫面穩定後再擷取。
- `blender.asset_preflight` 預設檢查目前影格套用修改器後的網格，可用 `evaluated:false` 查看基礎網格。它回傳三角面數、阻礙交付的問題或警示，以及每項最多 12 筆從 0 開始的索引。開口邊預設是警示，只有指定 `closed_surface:true` 才會阻擋。指定 `require_uv:true` 時，缺少或退化的 UV 也會阻擋。需要定位 UV 重疊時可用 `blender.uv_check`，交付時用 `blender.export_glb` 核對實際匯出三角面數。

上述流程參考了 [blender-director](https://github.com/arjun988/blender-skills/tree/main/.claude/skills/blender-director) 與 [qa-review](https://github.com/arjun988/blender-skills/tree/main/.claude/skills/qa-review)。

RAH 的 **Settings → Permissions → Advanced** 提供 Blender 整組權限。預設權限模式允許查詢，場景修改和輸出外掛檔案會要求確認。橋接程式使用目前 Windows 帳戶下的 `%LOCALAPPDATA%\rah\blender`，由 Blender 主執行緒處理請求。同帳戶能寫入該目錄的程式也能提交操作。修改逾時後，先查場景是否已更新再決定下一步。

此整合參考了 rust-blender-mcp 的 Blender 側欄、連線診斷和結構化工具操作方式。 [rust-blender-mcp](https://github.com/EL4CTEO/rust-blender-mcp)

## 測試

從倉庫根目錄執行。測試使用暫存目錄和 Blender 後台場景。

```powershell
python -B plugins/tools-blender/test_blender.py
```
