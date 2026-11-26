(() => {
    const check = (ok, label) => { if (!ok) throw new Error(label); };
    const close = (a, b) => Math.abs(a - b) < 0.1;
    const sameRect = (a, b) => ["x", "y", "width", "height"].every(k => close(a[k], b[k]));
    function element(tag, style, text = "") {
        const el = document.createElement(tag);
        el.setAttribute("style", style);
        el.textContent = text;
        document.body.append(el);
        return el;
    }
    function textRange(text, start, end) {
        const range = document.createRange();
        range.setStart(text, start);
        range.setEnd(text, end);
        return range;
    }
    const block = element("p", "margin:0; padding:12px; font:20px/80px monospace", "AB😀e\u0301Z");
    const text = block.firstChild;
    const aRange = textRange(text, 0, 1);
    const aList = aRange.getClientRects();
    const a = aRange.getBoundingClientRect();
    const b = textRange(text, 1, 2).getBoundingClientRect();
    const div = block.getBoundingClientRect();
    check(aList.length === 1 && sameRect(a, aList[0]), "one text fragment and a matching bounding rect");
    check(a.width > 0 && a.height > 0 && a.height < 80 && a.left > div.left,
        "text advance and font metrics inside block padding");
    check(close(a.right, b.left) && close(a.top, b.top), "adjacent glyphs");

    const caret = textRange(text, 1, 1).getClientRects();
    check(caret.length === 1 && caret[0].width === 0 && caret[0].height > 0 && close(caret[0].left, b.left),
        "collapsed range in text");
    const astral = textRange(text, 2, 4).getBoundingClientRect();
    check(astral.width > 0 &&
        sameRect(astral, textRange(text, 2, 3).getBoundingClientRect()) &&
        sameRect(astral, textRange(text, 3, 4).getBoundingClientRect()),
        "surrogate halves use the full typographic character unit");
    const accented = textRange(text, 4, 6).getBoundingClientRect();
    check(accented.width > 0 &&
        sameRect(accented, textRange(text, 4, 5).getBoundingClientRect()) &&
        sameRect(accented, textRange(text, 5, 6).getBoundingClientRect()),
        "partial grapheme uses the full typographic character unit");

    const spacing = element("p", "font:20px/40px monospace", "A  B").firstChild;
    const space = textRange(spacing, 1, 2).getBoundingClientRect();
    const exhausted = textRange(spacing, 2, 3).getBoundingClientRect();
    const following = textRange(spacing, 3, 4).getBoundingClientRect();
    check(space.width > 0 && close(space.right, following.left) && exhausted.width === 0,
        "a retained collapsible space contributes the one rendered advance");
    const preserved = element("p", "font:20px/40px monospace;white-space:pre", "A  B").firstChild;
    check(textRange(preserved, 1, 2).getBoundingClientRect().width > 0 &&
        textRange(preserved, 2, 3).getBoundingClientRect().width > 0,
        "ordinary preserved spaces retain both advances");

    const wrapped = element("p", "width:40px;overflow-wrap:anywhere;margin:0;font:20px/40px monospace",
        "ABCDEFGHIJ").firstChild;
    const wraps = textRange(wrapped, 0, wrapped.length).getClientRects();
    check(wraps.length > 1 && Array.from(wraps).every((rect, i) =>
        rect.width > 0 && (i === 0 || rect.top > wraps[i - 1].top)), "wrapped lines in content order");

    const contents = element("div", "display:contents");
    contents.innerHTML = "A<span style='font-weight:bold'>B</span>C";
    const full = document.createRange();
    full.selectNodeContents(contents);
    const nested = full.getClientRects(), span = contents.querySelector("span");
    check(nested.length === 4 && sameRect(nested[1], span.getBoundingClientRect()) &&
        nested[2].width > 0 && nested[0].left < nested[2].left && nested[2].left < nested[3].left,
        "text and selected element rectangles in content order");

    const transparent = element("div", "display:contents");
    transparent.innerHTML = "<div style='height:40px;font:16px/30px monospace'>A</div>" +
        "<div style='display:contents'><div style='height:40px;font:16px/30px monospace'>B</div></div>" +
        "<div style='display:none'><div>hidden</div></div>";
    const hoisted = document.createRange();
    hoisted.selectNode(transparent);
    const hoistedRects = hoisted.getClientRects();
    check(transparent.getClientRects().length === 0 && hoistedRects.length === 4 &&
        sameRect(hoistedRects[0], transparent.firstElementChild.getBoundingClientRect()) &&
        sameRect(hoistedRects[2], transparent.children[1].firstElementChild.getBoundingClientRect()) &&
        close(hoisted.getBoundingClientRect().height, 80),
        "selected display:contents ancestors expose their nested child border areas");

    transparent.style.display = "block";
    const regular = hoisted.getClientRects();
    check(regular.length === 3 && sameRect(regular[0], transparent.getBoundingClientRect()),
        "selected ordinary box covers child element border areas and preserves Text rectangles");
    transparent.style.display = "none";
    check(hoisted.getClientRects().length === 0 &&
        hoisted.getBoundingClientRect().height === 0, "display none hides the complete selected subtree");

    const leftText = element("p", "margin:0;line-height:60px", "ABCD").firstChild;
    const rightText = element("p", "margin:0;line-height:60px", "EFGH").firstChild;
    const spanning = document.createRange();
    spanning.setStart(leftText, leftText.length);
    spanning.setEnd(rightText, 1);
    check(spanning.getClientRects().length === 1 && sameRect(
        spanning.getBoundingClientRect(), textRange(rightText, 0, 1).getBoundingClientRect()),
        "empty first Text slice contributes no caret to a spanning selection");
    spanning.setStart(leftText, 3);
    spanning.setEnd(rightText, 0);
    check(spanning.getClientRects().length === 1 && sameRect(
        spanning.getBoundingClientRect(), textRange(leftText, 3, 4).getBoundingClientRect()),
        "empty last Text slice contributes no caret to a spanning selection");

    const comment = document.createComment("range inside a Comment");
    document.body.append(comment);
    const commentRange = document.createRange();
    commentRange.selectNodeContents(comment);
    check(commentRange.getClientRects().length === 0, "Comment data offsets describe no layout boxes");

    const scroll = element("div",
        "width:120px;height:70px;overflow:auto;transform:scale(2);transform-origin:0 0;font:20px/40px monospace");
    scroll.innerHTML = "<div style='height:80px'></div>ABC<div style='height:80px'></div>";
    const moved = textRange(scroll.childNodes[1], 0, 1);
    const before = moved.getBoundingClientRect(), beforeY = before.y;
    scroll.scrollTop = 31;
    const after = moved.getBoundingClientRect();
    check(after.width > 0 && close(after.width, before.width) && close(before.top - after.top, 62),
        "scroll within the text's transformed containing block");
    check(close(after.width / a.width, 2), "ancestor scale applies to the glyph advance");
    check(before.y === beforeY && before.top > after.top, "range rectangles are snapshots");

    const rotation = element("p", "font:20px/40px monospace;transform-origin:0 0", "AB");
    const rotatable = textRange(rotation.firstChild, 0, 1);
    const beforeRotate = rotatable.getBoundingClientRect();
    rotation.style.transform = "rotate(90deg)";
    const afterRotate = rotatable.getBoundingClientRect();
    check(close(afterRotate.width, beforeRotate.height) && close(afterRotate.height, beforeRotate.width),
        "rotated text reports the axis-aligned transformed glyph box");

    const rtl = element("p", "font:20px/40px monospace;direction:rtl;unicode-bidi:bidi-override", "AB").firstChild;
    check(textRange(rtl, 0, 1).getBoundingClientRect().left >
        textRange(rtl, 1, 2).getBoundingClientRect().left, "logical offsets in right-to-left text");

    const transformed = element("p", "font:20px/40px monospace;text-transform:uppercase", "ßa").firstChild;
    const expanded = textRange(transformed, 0, 1).getBoundingClientRect();
    const next = textRange(transformed, 1, 2).getBoundingClientRect();
    check(expanded.width > next.width && close(expanded.right, next.left),
        "text-transform expansion preserves shared origin and following offsets");

    const tail = text.splitText(1);
    check(aRange.getBoundingClientRect().width > 0 && sameRect(textRange(tail, 0, 1).getBoundingClientRect(), b),
        "splitText rebuilds the geometry index for new text identities");
    block.style.display = "none";
    check(textRange(tail, 0, 1).getClientRects().length === 0, "display none");
    check(element("p", "visibility:hidden", "box").getBoundingClientRect().height > 0 &&
        textRange(document.body.lastChild.firstChild, 0, 1).getClientRects().length === 1,
        "visibility hidden keeps layout");
    const control = element("textarea", "", "default value");
    check(control.getBoundingClientRect().width > 0 &&
        textRange(control.firstChild, 0, 1).getClientRects().length === 0, "input value is not DOM text");
    const detached = textRange(document.createTextNode("detached"), 0, 1);
    check(detached.getClientRects().length === 0 &&
        sameRect(detached.getBoundingClientRect(), {x:0,y:0,width:0,height:0}), "disconnected Text");

    return "ok";
})()
