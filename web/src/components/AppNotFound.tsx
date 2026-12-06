import { Link } from "@tanstack/react-router";

import { Button } from "./Button";
import { PageState } from "./PageState";

export function AppNotFound() {
	return (
		<div className="p-1.5 sm:p-4">
			<PageState
				variant="empty"
				title="Page not found"
				description="This path is not part of the Web console."
				action={
					<Button asChild>
						<Link to="/endpoints">Back to endpoints</Link>
					</Button>
				}
			/>
		</div>
	);
}
