'use strict';
'require view';
'require dom';

return view.extend({
	render: function() {
		var url = 'http://' + window.location.hostname + ':6170/';
		return E('div', {}, [
			E('p', {}, [
				_('The client UI keeps its own token login:'),
				' ',
				E('a', { href: url, target: '_blank', rel: 'noopener' }, url)
			]),
			E('iframe', {
				src: url,
				style: 'width:100%;height:80vh;border:1px solid #ddd;border-radius:6px'
			})
		]);
	},
	handleSaveApply: null,
	handleSave: null,
	handleReset: null
});
